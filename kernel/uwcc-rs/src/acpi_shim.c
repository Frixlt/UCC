// SPDX-License-Identifier: GPL-2.0-only
/*
 * Minimal C ACPI/WMI/hwmon/miscdevice FFI shim for the uwcc-rs freestanding Rust driver.
 *
 * Wraps Linux kernel APIs behind a C ABI:
 *   - ACPI INOU0000 method evaluation (ECRR, ECRW, SMRW, PWUP)
 *   - Modern struct wmi_driver event notification registration
 *   - Native hwmon_device_register_with_info() telemetry
 *   - /dev/uwcc miscdevice with full file_operations (.open, .unlocked_ioctl,
 *     .compat_ioctl, .read, .poll) delegating validation/dispatch and ring buffer
 *     management to Rust (uwcc_rs.rs)
 *
 * D3cold invariant (ADR-04 / ADR-05):
 *   All hwmon temperature, fan RPM, and PWM readings are fetched strictly
 *   from EC registers via ACPI ECRR. PCI GPU config space and NVIDIA power
 *   interfaces are never touched, preserving RTX dGPU D3cold residency.
 */

#ifdef __KERNEL__

#include <asm/byteorder.h>
#include <linux/acpi.h>
#include <linux/atomic.h>
#include <linux/capability.h>
#include <linux/delay.h>
#include <linux/device.h>
#include <linux/err.h>
#include <linux/errno.h>
#include <linux/minmax.h>
#include <linux/fs.h>
#include <linux/hwmon.h>
#include <linux/io.h>
#include <linux/ioport.h>
#include <linux/jiffies.h>
#include <linux/ktime.h>
#include <linux/limits.h>
#include <linux/pid.h>
#include <linux/sched.h>
#include <linux/miscdevice.h>
#include <linux/mod_devicetable.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/poll.h>
#include <linux/printk.h>
#include <linux/ratelimit.h>
#include <linux/reboot.h>
#include <linux/security.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/string.h>
#include <linux/suspend.h>
#include <linux/uaccess.h>
#include <linux/version.h>
#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 12, 0)
#include <linux/unaligned.h>
#else
#include <asm/unaligned.h>
#endif
#include <linux/wait.h>
#include <linux/workqueue.h>
#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 19, 0)
#define UWCC_SYSTEM_WQ system_percpu_wq
#else
#define UWCC_SYSTEM_WQ system_wq
#endif
#if IS_ENABLED(CONFIG_ACPI_WMI)
#include <linux/wmi.h>
#endif

#include "../include/uapi/uwcc.h"
#include "acpi_shim.h"

/* ACPI hardware ID for Uniwill EC control interface */
#define UWCC_ACPI_HID "INOU0000"

/* Standard Uniwill WMI event GUID */
#define UWCC_WMI_EVENT_GUID "ABBC0F72-8EA1-11D1-00A0-C90629100000"

/* Uniwill EC register addresses used by native hwmon and identity probe */
#define UWCC_EC_REG_PROJECT_ID   0x0740U
#define UWCC_EC_REG_EC_VER_HI    0x0454U
#define UWCC_EC_REG_EC_VER_LO    0x047DU

/* D3cold-safe EC temperature registers (degrees Celsius) */
#define UWCC_EC_REG_CPU_TEMP     0x043EU
#define UWCC_EC_REG_GPU_TEMP     0x044FU
#define UWCC_EC_TEMP_MAX_VALID_C 150U

/* Real tachometer RPM registers (16-bit: MSB/LSB) */
#define UWCC_EC_REG_FAN1_RPM_HI  0x0464U
#define UWCC_EC_REG_FAN1_RPM_LO  0x0465U
#define UWCC_EC_REG_FAN2_RPM_HI  0x046CU
#define UWCC_EC_REG_FAN2_RPM_LO  0x046DU
#define UWCC_EC_FAN_MAX_VALID_RPM 15000U

/* Fan PWM duty registers (Uniwill 0..=200 scale) */
#define UWCC_EC_REG_PWM1         0x075BU
#define UWCC_EC_REG_PWM2         0x075CU
#define UWCC_EC_PWM_MAX_RAW      200U

#define UWCC_EC_MAX_RETRIES     3U
#define UWCC_HWMON_CACHE_TTL_MS 350U
#define UWCC_FAN_SEQ_MAX_MS     50U

/*
 * DSDT TPNV OperationRegion layout (AMI BIOS / Uniwill X6AR55xY) used as a
 * verified fallback when BIOS omits the NvDDSN20 SSDT (MXDS/MXDM) in dGPU-only.
 */
#define UWCC_TPNV_OFF_VEND       0x31U
#define UWCC_TPNV_OFF_DPMF       0x35U
#define UWCC_TPNV_OFF_SDMF       0x36U
#define UWCC_TPNV_MIN_LEN        0x37U
#define UWCC_TPNV_MAX_LEN        0x1000U
#define UWCC_AMI_SWSMI_PORT      0xB2U
#define UWCC_AMI_SWSMI_MUX_CMD   0xB8U

enum uwcc_mux_backend_kind {
	UWCC_MUX_BACKEND_NONE = 0,
	UWCC_MUX_BACKEND_ACPI_METHODS = 1,
	UWCC_MUX_BACKEND_DSDT_TPNV = 2,
};

enum uwcc_hwmon_cache_slot {
	UWCC_CACHE_TEMP0 = 0,
	UWCC_CACHE_TEMP1,
	UWCC_CACHE_FAN0,
	UWCC_CACHE_FAN1,
	UWCC_CACHE_PWM0,
	UWCC_CACHE_PWM1,
	UWCC_CACHE_COUNT,
};

struct uwcc_hwmon_cache_entry {
	long value;
	ktime_t last_read;
	int err;
	bool valid;
};

struct uwcc_fan_rpm_seq {
	ktime_t hi_time;
	u8 hi;
	u8 lo;
	u8 stage; /* 0 = idle, 1 = saw hi, 2 = saw hi->lo */
};

static DEFINE_MUTEX(uwcc_ec_lock);
static DEFINE_SPINLOCK(uwcc_cache_lock);
static DEFINE_SPINLOCK(uwcc_state_lock);
static_assert(sizeof(struct uwcc_heartbeat) == 24);
static DEFINE_SPINLOCK(uwcc_deadman_lock);
static DECLARE_WAIT_QUEUE_HEAD(uwcc_wmi_wq);

struct uwcc_file_ctx;

struct uwcc_deadman_state {
	struct uwcc_file_ctx *owner_ctx;
	struct pid *owner_tgid;
	u64 owner_generation;
	u64 last_seq;
	u64 restore_epoch;
	u64 unknown_outcome_writes;
	u32 timeout_ms;
	ktime_t deadline;
	ktime_t scheduled_deadline;
	bool armed;
	bool tripped;
	bool suspending;
	bool rebooting;
	bool shutting_down;
	bool restore_pending;
	bool restore_only_if_idle;
	bool legacy_pwm_active;
	u8 backoff_step;
};

/* Protected by uwcc_deadman_lock (never held across sleeping calls or uwcc_ec_lock) */
static struct uwcc_deadman_state uwcc_deadman;
static u8 uwcc_project_id;
static void uwcc_deadman_work_fn(struct work_struct *work);
static DECLARE_DELAYED_WORK(uwcc_deadman_work, uwcc_deadman_work_fn);

/* Protected by uwcc_ec_lock */
static u8 uwcc_smrw_req_buf[64];
static struct uwcc_fan_rpm_seq uwcc_fan_rpm_seq[2];

/* Protected by uwcc_cache_lock (lock ordering: uwcc_ec_lock -> uwcc_cache_lock) */
static struct uwcc_hwmon_cache_entry uwcc_hwmon_cache[UWCC_CACHE_COUNT];

static acpi_handle uwcc_acpi_handle;
static acpi_handle uwcc_ecrr_handle;
static acpi_handle uwcc_ecrw_handle;
static acpi_handle uwcc_smrw_handle;
static acpi_handle uwcc_pwup_handle;
static acpi_handle uwcc_pwbt_handle;
static acpi_handle uwcc_pwdb_handle;
static acpi_handle uwcc_mux_handle;
static acpi_handle uwcc_mxds_handle;
static acpi_handle uwcc_mxdm_handle;
static enum uwcc_mux_backend_kind uwcc_mux_backend;
static acpi_handle uwcc_vend_handle;
static acpi_handle uwcc_dpmf_handle;
static acpi_handle uwcc_sdmf_handle;
static acpi_handle uwcc_blsc_handle;
static phys_addr_t uwcc_tpnv_phys;
static size_t uwcc_tpnv_len;
static atomic_t uwcc_mux_cold_reboot_pending = ATOMIC_INIT(0);
static u32 uwcc_mux_staged_mode; /* Protected by uwcc_ec_lock */
static bool uwcc_mux_staged_uncertain; /* Protected by uwcc_ec_lock */

static acpi_handle uwcc_resolve_method_handle(acpi_handle parent, const char *name)
{
	acpi_handle h = NULL;

	if (!parent)
		return NULL;
	if (ACPI_FAILURE(acpi_get_handle(parent, (acpi_string)name, &h)))
		return NULL;
	return h;
}
#if IS_ENABLED(CONFIG_ACPI_WMI)
static bool uwcc_wmi_registered;
static atomic_t uwcc_wmi_bound = ATOMIC_INIT(0);
#endif
static bool uwcc_misc_registered;
static bool uwcc_pm_notifier_registered;
static bool uwcc_reboot_notifier_registered;
static atomic_t uwcc_fan_writers = ATOMIC_INIT(0);
static struct device *uwcc_hwmon_dev;

/* --------------------------------------------------------------------------
 * Internal ACPI helpers (caller must hold uwcc_ec_lock)
 * -------------------------------------------------------------------------- */

static bool uwcc_acpi_is_transient_error(acpi_status status)
{
	return status == AE_TIME ||
	       status == AE_ERROR ||
	       status == AE_NO_HARDWARE_RESPONSE;
}

static int uwcc_ec_read_locked(u16 addr, u8 *out_val)
{
	union acpi_object arg;
	struct acpi_object_list params;
	unsigned long long result = 0;
	unsigned int attempt;
	acpi_status status;

	if (!uwcc_acpi_handle || !uwcc_ecrr_handle)
		return -ENODEV;

	arg.type = ACPI_TYPE_INTEGER;
	arg.integer.value = addr;

	params.count = 1;
	params.pointer = &arg;

	for (attempt = 0; attempt < UWCC_EC_MAX_RETRIES; attempt++) {
		status = acpi_evaluate_integer(uwcc_ecrr_handle, NULL, &params, &result);
		if (ACPI_SUCCESS(status)) {
			*out_val = (u8)(result & 0xFFU);
			return 0;
		}
		if (!uwcc_acpi_is_transient_error(status) ||
		    attempt + 1 >= UWCC_EC_MAX_RETRIES)
			break;
		usleep_range(1000, 2000);
	}

	return -EIO;
}

static bool uwcc_ec_reg_affects_fan_cache(u16 addr)
{
	return addr == 0x0727U || addr == 0x0751U || addr == 0x0752U ||
	       addr == 0x0786U || addr == 0x0787U ||
	       addr == 0x07C5U || addr == 0x07C6U ||
	       (addr >= 0x0F00U && addr <= 0x0F5FU) ||
	       addr == 0x1804U || addr == 0x1809U;
}

/*
 * F-14 / Zone 3 P0: On 0x1A chassis, 0x0751 BIT(6) (FAN_MODE_BOOST, mask 0x40)
 * is gated by the dead-man switch while BIT(7,5,4) performance-profile writes
 * stay outside manual fan control. On non-0x1A legacy Uniwill chassis,
 * 0x0751 BIT(7) (FAN_MODE_USER_BIT, mask 0x80) enables manual PWM fan control
 * and must also require an active dead-man lease (mask 0xC0).
 */
static bool uwcc_ec_write_is_manual_fan(u16 addr, u8 val)
{
	if (addr == 0x0751U) {
		u8 mask = (READ_ONCE(uwcc_project_id) != 0x1AU) ? 0xC0U : 0x40U;
		return (val & mask) != 0U;
	}
	return addr == 0x0787U || addr == 0x07C6U ||
	       (addr >= 0x0F00U && addr <= 0x0F5FU) ||
	       addr == 0x1804U || addr == 0x1809U;
}

/*
 * Safe auto-fan reset writes (clearing manual/boost bits on 0x0751, resetting
 * TCC offset 0x0786 or FAN_SWITCH_SPEED 0x0787 to 0x00, or clearing custom
 * curve latch on 0x07C6) remain permitted even when tripped or unclaimed (C03 / F-14).
 */
static bool uwcc_ec_write_is_safe_fan_auto(u16 addr, u8 val)
{
	if (addr == 0x0751U)
		return (val & 0xF0U) == 0U;
	if (addr == 0x0786U || addr == 0x0787U)
		return val == 0U;
	if (addr == 0x07C6U)
		return (val & 0x07U) == 0U;
	return false;
}

struct uwcc_ec_write_fence {
	const void *owner_ctx;
	u64 expected_gen;
	bool enforce;
};

static int uwcc_deadman_recheck_in_ec_lock(const void *owner_ctx, u64 expected_gen,
					   u16 addr, u8 val);

static void uwcc_invalidate_fan_cache_locked(void)
{
	unsigned int i;

	memset(uwcc_fan_rpm_seq, 0, sizeof(uwcc_fan_rpm_seq));
	spin_lock(&uwcc_cache_lock);
	for (i = UWCC_CACHE_FAN0; i <= UWCC_CACHE_PWM1; i++)
		uwcc_hwmon_cache[i].valid = false;
	spin_unlock(&uwcc_cache_lock);
}

/*
 * UCC-06: Mandatory write-dispatch frontier executed under uwcc_ec_lock
 * immediately before EVERY acpi_evaluate_object(ECRW) invocation (after any
 * blocking RMW read and before every retry attempt). Guarantees that once
 * authority is revoked, expired, or suspended, no new write enters ACPICA;
 * if an earlier attempt already entered ACPICA (dispatched_any), its physical
 * outcome is conservatively tracked as OutcomeUnknown until retired.
 */
static int uwcc_ec_write_dispatch_frontier_locked(const struct uwcc_ec_write_fence *fence,
						  u16 addr, u8 val,
						  bool dispatched_any)
{
	int ret;

	if (!fence || !fence->enforce)
		return 0;

	ret = uwcc_deadman_recheck_in_ec_lock(fence->owner_ctx, fence->expected_gen,
					      addr, val);
	if (ret) {
		if (dispatched_any) {
			u64 unknown_count;

			spin_lock(&uwcc_deadman_lock);
			unknown_count = ++uwcc_deadman.unknown_outcome_writes;
			spin_unlock(&uwcc_deadman_lock);
			pr_warn_ratelimited("uwcc_rs: unknown-outcome EC write at reg 0x%04x during fence retry (pending_unknown=%llu)\n",
					    addr, (unsigned long long)unknown_count);
			if (uwcc_ec_reg_affects_fan_cache(addr))
				uwcc_invalidate_fan_cache_locked();
		}
		return ret;
	}

	return 0;
}

static int uwcc_ec_write_locked(const struct uwcc_ec_write_fence *fence,
				u16 addr, u8 val)
{
	union acpi_object args[2];
	struct acpi_object_list params;
	unsigned int attempt;
	bool dispatched_any = false;
	acpi_status status;
	int ret;

	if (!uwcc_acpi_handle || !uwcc_ecrw_handle)
		return -ENODEV;

	args[0].type = ACPI_TYPE_INTEGER;
	args[0].integer.value = addr;
	args[1].type = ACPI_TYPE_INTEGER;
	args[1].integer.value = val;

	params.count = 2;
	params.pointer = args;

	for (attempt = 0; attempt < UWCC_EC_MAX_RETRIES; attempt++) {
		ret = uwcc_ec_write_dispatch_frontier_locked(fence, addr, val,
							     dispatched_any);
		if (ret)
			return ret;

		dispatched_any = true;
		status = acpi_evaluate_object(uwcc_ecrw_handle, NULL, &params, NULL);
		if (ACPI_SUCCESS(status)) {
			if (addr == 0x1804U || addr == 0x1809U) {
				spin_lock(&uwcc_deadman_lock);
				uwcc_deadman.legacy_pwm_active = true;
				spin_unlock(&uwcc_deadman_lock);
			}
			if (uwcc_ec_reg_affects_fan_cache(addr))
				uwcc_invalidate_fan_cache_locked();
			return 0;
		}
		if (!uwcc_acpi_is_transient_error(status) ||
		    attempt + 1 >= UWCC_EC_MAX_RETRIES)
			break;
		usleep_range(1000, 2000);
	}

	if (dispatched_any) {
		u64 unknown_count;

		spin_lock(&uwcc_deadman_lock);
		unknown_count = ++uwcc_deadman.unknown_outcome_writes;
		spin_unlock(&uwcc_deadman_lock);
		pr_warn_ratelimited("uwcc_rs: unknown-outcome EC write at reg 0x%04x after retry exhaustion (pending_unknown=%llu)\n",
				    addr, (unsigned long long)unknown_count);
		if (uwcc_ec_reg_affects_fan_cache(addr))
			uwcc_invalidate_fan_cache_locked();
	}

	return -EIO;
}

static bool uwcc_hwmon_cache_try_get(enum uwcc_hwmon_cache_slot slot,
				     long *val, int *out_ret)
{
	struct uwcc_hwmon_cache_entry *entry;
	ktime_t now = ktime_get_boottime();
	bool hit = false;

	spin_lock(&uwcc_cache_lock);
	entry = &uwcc_hwmon_cache[slot];
	if (entry->valid &&
	    ktime_before(now,
			 ktime_add_ms(entry->last_read, UWCC_HWMON_CACHE_TTL_MS))) {
		*out_ret = entry->err;
		if (!entry->err)
			*val = entry->value;
		hit = true;
	}
	spin_unlock(&uwcc_cache_lock);

	return hit;
}

static void uwcc_hwmon_cache_update_from_ec_byte(u16 addr, u8 raw)
{
	struct uwcc_hwmon_cache_entry *entry;
	enum uwcc_hwmon_cache_slot slot;
	ktime_t now = 0;
	bool have_now = false;
	long computed = 0;
	int err = 0;

	switch (addr) {
	case UWCC_EC_REG_CPU_TEMP:
		slot = UWCC_CACHE_TEMP0;
		if (raw == 0 || raw > UWCC_EC_TEMP_MAX_VALID_C)
			err = -ENODATA;
		else
			computed = (long)raw * 1000L;
		break;

	case UWCC_EC_REG_GPU_TEMP:
		slot = UWCC_CACHE_TEMP1;
		if (raw == 0 || raw > UWCC_EC_TEMP_MAX_VALID_C)
			err = -ENODATA;
		else
			computed = (long)raw * 1000L;
		break;

	case UWCC_EC_REG_PWM1:
		slot = UWCC_CACHE_PWM0;
		if (raw > UWCC_EC_PWM_MAX_RAW) {
			err = -ENODATA;
		} else {
			/* Scale Uniwill 0..=200 duty cycle to standard Linux hwmon 0..=255 */
			computed = ((long)raw * 255L + 100L) / (long)UWCC_EC_PWM_MAX_RAW;
		}
		break;

	case UWCC_EC_REG_PWM2:
		slot = UWCC_CACHE_PWM1;
		if (raw > UWCC_EC_PWM_MAX_RAW) {
			err = -ENODATA;
		} else {
			/* Scale Uniwill 0..=200 duty cycle to standard Linux hwmon 0..=255 */
			computed = ((long)raw * 255L + 100L) / (long)UWCC_EC_PWM_MAX_RAW;
		}
		break;

	case UWCC_EC_REG_FAN1_RPM_HI:
	case UWCC_EC_REG_FAN2_RPM_HI: {
		unsigned int idx = (addr == UWCC_EC_REG_FAN1_RPM_HI) ? 0U : 1U;
		struct uwcc_fan_rpm_seq *seq = &uwcc_fan_rpm_seq[idx];

		now = ktime_get_boottime();
		have_now = true;
		if (seq->stage == 2 &&
		    raw == seq->hi &&
		    ktime_before(now, ktime_add_ms(seq->hi_time, UWCC_FAN_SEQ_MAX_MS))) {
			u16 rpm = ((u16)seq->hi << 8) | (u16)seq->lo;

			seq->stage = 0;
			slot = (idx == 0U) ? UWCC_CACHE_FAN0 : UWCC_CACHE_FAN1;
			if (rpm == 0xFFFFU || rpm > UWCC_EC_FAN_MAX_VALID_RPM)
				err = -ENODATA;
			else
				computed = (long)rpm;
			break;
		}
		seq->hi = raw;
		seq->hi_time = now;
		seq->stage = 1;
		return;
	}

	case UWCC_EC_REG_FAN1_RPM_LO:
	case UWCC_EC_REG_FAN2_RPM_LO: {
		unsigned int idx = (addr == UWCC_EC_REG_FAN1_RPM_LO) ? 0U : 1U;
		struct uwcc_fan_rpm_seq *seq = &uwcc_fan_rpm_seq[idx];

		if (seq->stage == 1 &&
		    ktime_before(ktime_get_boottime(),
				 ktime_add_ms(seq->hi_time, UWCC_FAN_SEQ_MAX_MS))) {
			seq->lo = raw;
			seq->stage = 2;
		} else {
			seq->stage = 0;
		}
		return;
	}

	default:
		return;
	}

	if (!have_now)
		now = ktime_get_boottime();

	spin_lock(&uwcc_cache_lock);
	entry = &uwcc_hwmon_cache[slot];
	entry->value = computed;
	entry->err = err;
	entry->last_read = now;
	entry->valid = true;
	spin_unlock(&uwcc_cache_lock);
}

/* --------------------------------------------------------------------------
 * Public serialized ACPI FFI
 * -------------------------------------------------------------------------- */

static bool uwcc_deadman_is_quiescing(void);

int uwcc_acpi_ec_read(u16 addr, u8 *out_val)
{
	int ret;

	if (!out_val)
		return -EINVAL;
	if (uwcc_deadman_is_quiescing())
		return -EAGAIN;

	if (mutex_lock_interruptible(&uwcc_ec_lock))
		return -ERESTARTSYS;
	ret = uwcc_ec_read_locked(addr, out_val);
	if (!ret)
		uwcc_hwmon_cache_update_from_ec_byte(addr, *out_val);
	mutex_unlock(&uwcc_ec_lock);

	return ret;
}

static int uwcc_ec_rmw_locked(const struct uwcc_ec_write_fence *fence,
			      u16 addr, u8 write_mask, u8 force_clear_mask, u8 val)
{
	u8 cur = 0;
	u8 next;
	int ret;

	if (write_mask == 0U && force_clear_mask == 0U)
		return -EACCES;
	if ((addr == 0x1804U || addr == 0x1809U) && val > UWCC_EC_PWM_MAX_RAW)
		return -EINVAL;

	if ((u8)(write_mask | force_clear_mask) == 0xFFU) {
		next = (u8)((val & write_mask) & ~force_clear_mask);
		return uwcc_ec_write_locked(fence, addr, next);
	}

	ret = uwcc_ec_read_locked(addr, &cur);
	if (ret)
		return ret;

	next = (u8)(((cur & ~write_mask) | (val & write_mask)) & ~force_clear_mask);
	return uwcc_ec_write_locked(fence, addr, next);
}

int uwcc_acpi_ec_rmw(const void *owner_ctx, u64 expected_gen,
		     u16 addr, u8 write_mask, u8 force_clear_mask, u8 val)
{
	const struct uwcc_ec_write_fence fence = {
		.owner_ctx = owner_ctx,
		.expected_gen = expected_gen,
		.enforce = true,
	};
	int ret;

	if (write_mask == 0U && force_clear_mask == 0U)
		return -EACCES;

	if (mutex_lock_interruptible(&uwcc_ec_lock))
		return -ERESTARTSYS;

	/*
	 * Pre-read fast-fail avoids issuing an unnecessary blocking ECRR when
	 * authority is already stale; uwcc_ec_write_locked re-enforces the same
	 * fence at every ECRW dispatch frontier after ECRR and before each retry.
	 * Full-byte writes skip ECRR entirely, so the dispatch frontier suffices.
	 */
	if ((u8)(write_mask | force_clear_mask) != 0xFFU) {
		ret = uwcc_deadman_recheck_in_ec_lock(owner_ctx, expected_gen, addr, val);
		if (ret) {
			mutex_unlock(&uwcc_ec_lock);
			return ret;
		}
	}

	ret = uwcc_ec_rmw_locked(&fence, addr, write_mask, force_clear_mask, val);

	mutex_unlock(&uwcc_ec_lock);
	return ret;
}

static int uwcc_ec_restore_fan_auto_locked(void)
{
	int ret1, ret2, ret3;
	bool clear_legacy_bit7;
	u8 reg751_mask;

	if (!uwcc_acpi_handle || !uwcc_ecrr_handle || !uwcc_ecrw_handle)
		return -ENODEV;

	/*
	 * Clear 0x07C6 BIT(2..0) (mask 0x07), 0x0751 manual/boost bits via RMW,
	 * and reset FAN_SWITCH_SPEED (0x0787) to 0x00.
	 * On 0x1A with pure RamFan 1.5 (legacy_pwm_active == false), clear only
	 * BIT(6) (0x40) to preserve performance-mode bits (F-14). On non-0x1A
	 * legacy chassis or whenever legacy PWM (0x1804/0x1809) was written,
	 * clear BIT(7) | BIT(6) (0xC0) so fans cannot remain stuck at 0% PWM.
	 */
	spin_lock(&uwcc_deadman_lock);
	clear_legacy_bit7 = (READ_ONCE(uwcc_project_id) != 0x1AU) || uwcc_deadman.legacy_pwm_active;
	spin_unlock(&uwcc_deadman_lock);
	reg751_mask = clear_legacy_bit7 ? 0xC0U : 0x40U;

	ret1 = uwcc_ec_rmw_locked(NULL, 0x07C6U, 0x07U, 0x07U, 0x00U);
	ret2 = uwcc_ec_rmw_locked(NULL, 0x0751U, reg751_mask, reg751_mask, 0x00U);
	ret3 = uwcc_ec_rmw_locked(NULL, 0x0787U, 0xFFU, 0xFFU, 0x00U);

	uwcc_invalidate_fan_cache_locked();

	if (!ret1 && !ret2 && !ret3) {
		u64 cleared;

		spin_lock(&uwcc_deadman_lock);
		cleared = uwcc_deadman.unknown_outcome_writes;
		uwcc_deadman.unknown_outcome_writes = 0;
		uwcc_deadman.legacy_pwm_active = false;
		spin_unlock(&uwcc_deadman_lock);
		if (cleared > 0)
			pr_info_ratelimited("uwcc_rs: retired %llu unknown-outcome EC write(s) after fan auto restore\n",
					    (unsigned long long)cleared);
	}

	return ret1 ? ret1 : (ret2 ? ret2 : ret3);
}

static int uwcc_acpi_restore_fan_auto(void)
{
	int ret;

	mutex_lock(&uwcc_ec_lock);
	ret = uwcc_ec_restore_fan_auto_locked();
	mutex_unlock(&uwcc_ec_lock);
	return ret;
}

static unsigned int uwcc_deadman_backoff_ms(u8 step)
{
	switch (step) {
	case 0:
		return 100U;
	case 1:
		return 250U;
	case 2:
		return 500U;
	default:
		return 1000U;
	}
}

static void uwcc_deadman_schedule_restore_locked(bool only_if_idle, unsigned long delay_jiffies)
{
	if (!uwcc_deadman.restore_pending) {
		uwcc_deadman.restore_only_if_idle = only_if_idle;
		uwcc_deadman.restore_epoch++;
	} else if (!only_if_idle && uwcc_deadman.restore_only_if_idle) {
		uwcc_deadman.restore_only_if_idle = false;
		uwcc_deadman.restore_epoch++;
	}
	uwcc_deadman.restore_pending = true;
	uwcc_deadman.backoff_step = 0;
	uwcc_deadman.scheduled_deadline = ktime_add_ms(ktime_get_boottime(),
						       jiffies_to_msecs(delay_jiffies));
	mod_delayed_work(UWCC_SYSTEM_WQ, &uwcc_deadman_work, delay_jiffies);
}

static bool uwcc_bounded_restore_cancel;

static void uwcc_deadman_trigger_restore_nonblocking(bool only_if_idle)
{
	u64 epoch;
	bool eff_only_if_idle;
	int ret;

	spin_lock(&uwcc_deadman_lock);
	if (uwcc_deadman.armed) {
		spin_unlock(&uwcc_deadman_lock);
		return;
	}
	if (!uwcc_deadman.restore_pending) {
		uwcc_deadman.restore_only_if_idle = only_if_idle;
		uwcc_deadman.restore_epoch++;
	} else if (!only_if_idle && uwcc_deadman.restore_only_if_idle) {
		/* Never downgrade an already-pending mandatory restore to only_if_idle. */
		uwcc_deadman.restore_only_if_idle = false;
		uwcc_deadman.restore_epoch++;
	}
	uwcc_deadman.restore_pending = true;
	uwcc_deadman.backoff_step = 0;
	epoch = uwcc_deadman.restore_epoch;
	eff_only_if_idle = uwcc_deadman.restore_only_if_idle;
	spin_unlock(&uwcc_deadman_lock);

	if (mutex_trylock(&uwcc_ec_lock)) {
		bool still_valid;

		spin_lock(&uwcc_deadman_lock);
		still_valid = uwcc_deadman.restore_pending &&
			      uwcc_deadman.restore_epoch == epoch &&
			      !uwcc_bounded_restore_cancel;
		eff_only_if_idle = uwcc_deadman.restore_only_if_idle;
		spin_unlock(&uwcc_deadman_lock);
		if (!still_valid) {
			mutex_unlock(&uwcc_ec_lock);
			return;
		}
		if (eff_only_if_idle && atomic_read(&uwcc_fan_writers) != 0) {
			mutex_unlock(&uwcc_ec_lock);
			spin_lock(&uwcc_deadman_lock);
			if (uwcc_deadman.restore_epoch == epoch && uwcc_deadman.restore_only_if_idle) {
				uwcc_deadman.restore_pending = false;
				uwcc_deadman.restore_only_if_idle = false;
			}
			spin_unlock(&uwcc_deadman_lock);
			return;
		}
		ret = uwcc_ec_restore_fan_auto_locked();
		mutex_unlock(&uwcc_ec_lock);
		if (ret == 0 || ret == -ENODEV) {
			spin_lock(&uwcc_deadman_lock);
			if (uwcc_deadman.restore_epoch == epoch) {
				uwcc_deadman.restore_pending = false;
				uwcc_deadman.restore_only_if_idle = false;
				uwcc_deadman.backoff_step = 0;
			}
			spin_unlock(&uwcc_deadman_lock);
			return;
		}
		pr_crit_ratelimited("uwcc_rs: dead-man restore failed on release (%d), scheduling retry\n",
				    ret);
	}

	spin_lock(&uwcc_deadman_lock);
	if (uwcc_deadman.restore_pending &&
	    uwcc_deadman.restore_epoch == epoch &&
	    !uwcc_deadman.shutting_down &&
	    !uwcc_deadman.suspending)
		mod_delayed_work(UWCC_SYSTEM_WQ, &uwcc_deadman_work, 0);
	spin_unlock(&uwcc_deadman_lock);
}

static DECLARE_WAIT_QUEUE_HEAD(uwcc_bounded_restore_wq);
static atomic64_t uwcc_bounded_restore_seq = ATOMIC64_INIT(0);
static bool uwcc_bounded_restore_active;
static u64 uwcc_bounded_restore_epoch;
static unsigned int uwcc_bounded_restore_retries;

static void uwcc_bounded_restore_work_fn(struct work_struct *work)
{
	u64 epoch;
	unsigned int attempt, max_attempts;
	bool still_valid;
	int ret;

	(void)work;
	spin_lock(&uwcc_deadman_lock);
	epoch = uwcc_bounded_restore_epoch;
	max_attempts = max(1U, uwcc_bounded_restore_retries);
	still_valid = uwcc_deadman.restore_pending &&
		      uwcc_deadman.restore_epoch == epoch &&
		      !uwcc_bounded_restore_cancel;
	spin_unlock(&uwcc_deadman_lock);

	for (attempt = 0; still_valid && attempt < max_attempts; attempt++) {
		if (!mutex_trylock(&uwcc_ec_lock)) {
			usleep_range(2000, 3000);
			spin_lock(&uwcc_deadman_lock);
			still_valid = uwcc_deadman.restore_pending &&
				      uwcc_deadman.restore_epoch == epoch &&
				      !uwcc_bounded_restore_cancel;
			spin_unlock(&uwcc_deadman_lock);
			continue;
		}

		spin_lock(&uwcc_deadman_lock);
		still_valid = uwcc_deadman.restore_pending &&
			      uwcc_deadman.restore_epoch == epoch &&
			      !uwcc_bounded_restore_cancel;
		spin_unlock(&uwcc_deadman_lock);
		if (!still_valid) {
			mutex_unlock(&uwcc_ec_lock);
			break;
		}

		ret = uwcc_ec_restore_fan_auto_locked();
		mutex_unlock(&uwcc_ec_lock);
		if (ret == 0 || ret == -ENODEV) {
			spin_lock(&uwcc_deadman_lock);
			if (uwcc_deadman.restore_epoch == epoch) {
				uwcc_deadman.restore_pending = false;
				uwcc_deadman.restore_only_if_idle = false;
				uwcc_deadman.backoff_step = 0;
				uwcc_bounded_restore_active = false;
				uwcc_bounded_restore_cancel = false;
				atomic64_inc(&uwcc_bounded_restore_seq);
				spin_unlock(&uwcc_deadman_lock);
				wake_up_all(&uwcc_bounded_restore_wq);
				return;
			}
			if (uwcc_deadman.restore_pending &&
			    !uwcc_deadman.restore_only_if_idle &&
			    !uwcc_deadman.shutting_down &&
			    !uwcc_deadman.suspending) {
				epoch = uwcc_deadman.restore_epoch;
				still_valid = true;
				spin_unlock(&uwcc_deadman_lock);
				continue;
			}
			uwcc_bounded_restore_active = false;
			uwcc_bounded_restore_cancel = false;
			atomic64_inc(&uwcc_bounded_restore_seq);
			spin_unlock(&uwcc_deadman_lock);
			wake_up_all(&uwcc_bounded_restore_wq);
			return;
		}
		usleep_range(2000, 3000);
		spin_lock(&uwcc_deadman_lock);
		if (uwcc_deadman.restore_pending &&
		    !uwcc_deadman.restore_only_if_idle &&
		    !uwcc_deadman.shutting_down &&
		    !uwcc_deadman.suspending &&
		    uwcc_deadman.restore_epoch != epoch) {
			epoch = uwcc_deadman.restore_epoch;
		}
		still_valid = uwcc_deadman.restore_pending &&
			      uwcc_deadman.restore_epoch == epoch &&
			      !uwcc_bounded_restore_cancel;
		spin_unlock(&uwcc_deadman_lock);
	}

	spin_lock(&uwcc_deadman_lock);
	uwcc_bounded_restore_active = false;
	uwcc_bounded_restore_cancel = false;
	atomic64_inc(&uwcc_bounded_restore_seq);
	spin_unlock(&uwcc_deadman_lock);
	wake_up_all(&uwcc_bounded_restore_wq);
}

static DECLARE_WORK(uwcc_bounded_restore_work, uwcc_bounded_restore_work_fn);

/*
 * Bounded-wait restore helper for PM suspend/hibernation and reboot notifiers:
 * offloads the synchronous ACPI EC restore onto `wq` (callers pass
 * `system_freezable_wq` for PM suspend/hibernation and `UWCC_SYSTEM_WQ` for
 * reboot/poweroff) and waits at most `max_retries * 10 ms` via
 * `wait_event_timeout()`, ensuring that a wedged ACPICA evaluator can never
 * hang a reboot or suspend notifier.
 */
static void uwcc_deadman_trigger_restore_bounded(unsigned int max_retries,
						 struct workqueue_struct *wq)
{
	unsigned long timeout_ms = max(10U, max_retries * 10U);
	unsigned long deadline = jiffies + msecs_to_jiffies(timeout_ms);
	unsigned long rem = 0;
	bool queued = false;

	if (!wq)
		wq = UWCC_SYSTEM_WQ;

	for (;;) {
		unsigned long now, budget;
		s64 start_seq;

		queued = false;
		spin_lock(&uwcc_deadman_lock);
		if (!uwcc_deadman.restore_pending || uwcc_deadman.restore_only_if_idle) {
			uwcc_deadman.restore_pending = true;
			uwcc_deadman.restore_only_if_idle = false;
			uwcc_deadman.restore_epoch++;
			uwcc_deadman.backoff_step = 0;
		}
		if (!uwcc_deadman.suspending)
			uwcc_bounded_restore_cancel = false;
		start_seq = atomic64_read(&uwcc_bounded_restore_seq);
		if (!uwcc_bounded_restore_active) {
			uwcc_bounded_restore_active = true;
			uwcc_bounded_restore_cancel = false;
			uwcc_bounded_restore_epoch = uwcc_deadman.restore_epoch;
			uwcc_bounded_restore_retries = max(1U, max_retries);
			queued = true;
		}
		spin_unlock(&uwcc_deadman_lock);

		if (queued)
			queue_work(wq, &uwcc_bounded_restore_work);

		now = jiffies;
		if (time_after_eq(now, deadline)) {
			rem = 0;
			break;
		}
		budget = deadline - now;
		rem = wait_event_timeout(uwcc_bounded_restore_wq,
					 atomic64_read(&uwcc_bounded_restore_seq) != start_seq,
					 budget);
		if (rem == 0)
			break;

		spin_lock(&uwcc_deadman_lock);
		if (!uwcc_deadman.restore_pending || uwcc_deadman.shutting_down) {
			spin_unlock(&uwcc_deadman_lock);
			break;
		}
		spin_unlock(&uwcc_deadman_lock);
	}

	spin_lock(&uwcc_deadman_lock);
	if (uwcc_deadman.restore_pending) {
		if (uwcc_deadman.suspending) {
			/*
			 * Cancel further bounded retries while suspending without
			 * bumping restore_epoch so a late ret == 0 still clears
			 * restore_pending.
			 */
			uwcc_bounded_restore_cancel = true;
		}
		spin_unlock(&uwcc_deadman_lock);
		pr_crit("uwcc_rs: bounded fan auto-restore incomplete after %lu ms (pending=1)\n",
			timeout_ms);
		spin_lock(&uwcc_deadman_lock);
	}
	if (uwcc_deadman.restore_pending &&
	    !uwcc_deadman.shutting_down &&
	    !uwcc_deadman.suspending)
		mod_delayed_work(UWCC_SYSTEM_WQ, &uwcc_deadman_work, 0);
	spin_unlock(&uwcc_deadman_lock);
}

/*
 * Caller MUST hold `uwcc_deadman_lock`.
 * Re-arms `uwcc_deadman_work` for the active lease deadline whenever a shared
 * workqueue run completes `restore_pending` (or exits early) while a lease is
 * armed, preventing silent timer disarm.
 */
/* Caller MUST hold `uwcc_deadman_lock`; caller MUST `put_pid()` returned pointer after unlock. */
static struct pid *uwcc_deadman_clear_owner_locked(void)
{
	struct pid *old_pid = uwcc_deadman.owner_tgid;

	uwcc_deadman.owner_ctx = NULL;
	uwcc_deadman.owner_tgid = NULL;
	return old_pid;
}

static struct pid *uwcc_deadman_rearm_if_armed_locked(void)
{
	ktime_t now;
	s64 rem_ms;

	if (!uwcc_deadman.armed || uwcc_deadman.tripped ||
	    uwcc_deadman.restore_pending || uwcc_deadman.shutting_down)
		return NULL;

	now = ktime_get_boottime();
	if (ktime_before(now, uwcc_deadman.deadline)) {
		rem_ms = ktime_ms_delta(uwcc_deadman.deadline, now);
		if (rem_ms < 1)
			rem_ms = 1;
		uwcc_deadman.scheduled_deadline = uwcc_deadman.deadline;
		mod_delayed_work(UWCC_SYSTEM_WQ, &uwcc_deadman_work,
				 msecs_to_jiffies((unsigned long)rem_ms));
		return NULL;
	} else {
		/* Deadline already elapsed while restore was running -> trip immediately. */
		struct pid *old_pid = uwcc_deadman_clear_owner_locked();

		uwcc_deadman.armed = false;
		uwcc_deadman.tripped = true;
		uwcc_deadman.restore_pending = true;
		uwcc_deadman.restore_only_if_idle = false;
		uwcc_deadman.backoff_step = 0;
		uwcc_deadman.restore_epoch++;
		mod_delayed_work(UWCC_SYSTEM_WQ, &uwcc_deadman_work, 0);
		return old_pid;
	}
}

static void uwcc_deadman_work_fn(struct work_struct *work)
{
	bool do_restore = false;
	bool only_if_idle = false;
	u64 epoch = 0;
	unsigned int delay_ms = 1000U;
	struct pid *old_pid = NULL;
	int ret;

	(void)work;

	spin_lock(&uwcc_deadman_lock);
	if (uwcc_deadman.shutting_down || uwcc_deadman.suspending) {
		spin_unlock(&uwcc_deadman_lock);
		return;
	}
	if (uwcc_deadman.restore_pending) {
		do_restore = true;
		only_if_idle = uwcc_deadman.restore_only_if_idle;
		epoch = uwcc_deadman.restore_epoch;
	} else if (uwcc_deadman.armed && !uwcc_deadman.tripped) {
		ktime_t now = ktime_get_boottime();

		if (ktime_before(now, uwcc_deadman.deadline)) {
			s64 rem_ms = ktime_ms_delta(uwcc_deadman.deadline, now);

			if (rem_ms < 1)
				rem_ms = 1;
			uwcc_deadman.scheduled_deadline = uwcc_deadman.deadline;
			mod_delayed_work(UWCC_SYSTEM_WQ, &uwcc_deadman_work,
					 msecs_to_jiffies((unsigned long)rem_ms));
		} else {
			old_pid = uwcc_deadman_clear_owner_locked();
			uwcc_deadman.armed = false;
			uwcc_deadman.tripped = true;
			uwcc_deadman.restore_pending = true;
			uwcc_deadman.restore_only_if_idle = false;
			uwcc_deadman.backoff_step = 0;
			epoch = ++uwcc_deadman.restore_epoch;
			do_restore = true;
			only_if_idle = false;
		}
	}
	spin_unlock(&uwcc_deadman_lock);
	put_pid(old_pid);
	old_pid = NULL;

	if (!do_restore)
		return;

	if (!mutex_trylock(&uwcc_ec_lock)) {
		bool rescheduled = false;

		spin_lock(&uwcc_deadman_lock);
		if (uwcc_deadman.restore_pending &&
		    !uwcc_deadman.shutting_down &&
		    !uwcc_deadman.suspending) {
			delay_ms = uwcc_deadman_backoff_ms(uwcc_deadman.backoff_step);
			if (uwcc_deadman.backoff_step < 3)
				uwcc_deadman.backoff_step++;
			mod_delayed_work(UWCC_SYSTEM_WQ, &uwcc_deadman_work,
					 msecs_to_jiffies(delay_ms));
			rescheduled = true;
		} else {
			old_pid = uwcc_deadman_rearm_if_armed_locked();
		}
		spin_unlock(&uwcc_deadman_lock);
		put_pid(old_pid);
		old_pid = NULL;
		if (rescheduled)
			pr_crit_ratelimited("uwcc_rs: dead-man restore deferred (EC lock busy), retrying in %u ms\n",
					    delay_ms);
		return;
	}

	spin_lock(&uwcc_deadman_lock);
	do_restore = uwcc_deadman.restore_pending && uwcc_deadman.restore_epoch == epoch;
	only_if_idle = uwcc_deadman.restore_only_if_idle;
	spin_unlock(&uwcc_deadman_lock);

	if (!do_restore) {
		mutex_unlock(&uwcc_ec_lock);
		spin_lock(&uwcc_deadman_lock);
		old_pid = uwcc_deadman_rearm_if_armed_locked();
		spin_unlock(&uwcc_deadman_lock);
		put_pid(old_pid);
		return;
	}

	if (only_if_idle && atomic_read(&uwcc_fan_writers) != 0) {
		mutex_unlock(&uwcc_ec_lock);
		spin_lock(&uwcc_deadman_lock);
		if (uwcc_deadman.restore_epoch == epoch && uwcc_deadman.restore_only_if_idle) {
			uwcc_deadman.restore_pending = false;
			uwcc_deadman.restore_only_if_idle = false;
			uwcc_deadman.backoff_step = 0;
		}
		old_pid = uwcc_deadman_rearm_if_armed_locked();
		spin_unlock(&uwcc_deadman_lock);
		put_pid(old_pid);
		return;
	}

	ret = uwcc_ec_restore_fan_auto_locked();
	mutex_unlock(&uwcc_ec_lock);

	if (ret == 0 || ret == -ENODEV) {
		spin_lock(&uwcc_deadman_lock);
		if (uwcc_deadman.restore_epoch == epoch) {
			uwcc_deadman.restore_pending = false;
			uwcc_deadman.restore_only_if_idle = false;
			uwcc_deadman.backoff_step = 0;
		}
		old_pid = uwcc_deadman_rearm_if_armed_locked();
		spin_unlock(&uwcc_deadman_lock);
		put_pid(old_pid);
		if (ret == 0)
			pr_warn("uwcc_rs: dead-man switch restored automatic EC fan control\n");
		return;
	}

	{
		bool rescheduled = false;

		spin_lock(&uwcc_deadman_lock);
		if (uwcc_deadman.restore_pending &&
		    !uwcc_deadman.shutting_down &&
		    !uwcc_deadman.suspending) {
			uwcc_deadman.backoff_step = 3;
			mod_delayed_work(UWCC_SYSTEM_WQ, &uwcc_deadman_work,
					 msecs_to_jiffies(1000U));
			rescheduled = true;
		} else {
			old_pid = uwcc_deadman_rearm_if_armed_locked();
		}
		spin_unlock(&uwcc_deadman_lock);
		put_pid(old_pid);
		old_pid = NULL;
		if (rescheduled)
			pr_crit_ratelimited("uwcc_rs: dead-man switch failed to restore auto fan control (%d), retrying in 1000 ms\n",
					    ret);
	}
}

/* Re-authorize under uwcc_ec_lock immediately before ACPI EC write (eliminates TOCTOU). */
static int uwcc_deadman_recheck_in_ec_lock(const void *owner_ctx, u64 expected_gen,
					   u16 addr, u8 val)
{
	struct pid *old_pid = NULL;
	int ret = 0;

	spin_lock(&uwcc_deadman_lock);
	if (uwcc_deadman.suspending || uwcc_deadman.rebooting || uwcc_deadman.shutting_down) {
		ret = -EBUSY;
	} else if (!uwcc_ec_write_is_manual_fan(addr, val) ||
		   uwcc_ec_write_is_safe_fan_auto(addr, val)) {
		ret = 0;
	} else if (uwcc_deadman.tripped || uwcc_deadman.restore_pending) {
		ret = -ESTALE;
	} else if (!uwcc_deadman.armed || uwcc_deadman.owner_generation == 0ULL) {
		ret = -EPIPE;
	} else if (uwcc_deadman.owner_ctx != owner_ctx ||
		   uwcc_deadman.owner_tgid != task_tgid(current)) {
		ret = -EBUSY;
	} else if (uwcc_deadman.owner_generation != expected_gen) {
		ret = -ESTALE;
	} else if (!ktime_before(ktime_get_boottime(), uwcc_deadman.deadline)) {
		old_pid = uwcc_deadman_clear_owner_locked();
		uwcc_deadman.armed = false;
		uwcc_deadman.tripped = true;
		uwcc_deadman_schedule_restore_locked(false, 0);
		ret = -ESTALE;
	}
	spin_unlock(&uwcc_deadman_lock);
	put_pid(old_pid);
	return ret;
}

static int uwcc_deadman_check_manual_fan_write(struct uwcc_file_ctx *ctx, u16 addr, u8 val,
					       u64 *out_owner_gen)
{
	struct pid *old_pid = NULL;
	int ret = 0;

	if (out_owner_gen)
		*out_owner_gen = 0ULL;

	spin_lock(&uwcc_deadman_lock);
	if (uwcc_deadman.suspending || uwcc_deadman.rebooting || uwcc_deadman.shutting_down) {
		ret = -EBUSY;
	} else if (uwcc_ec_write_is_safe_fan_auto(addr, val)) {
		ret = 0;
	} else if (uwcc_deadman.tripped || uwcc_deadman.restore_pending) {
		ret = -ESTALE;
	} else if (!uwcc_deadman.armed || uwcc_deadman.owner_generation == 0ULL) {
		ret = -EPIPE;
	} else if (uwcc_deadman.owner_ctx != ctx ||
		   uwcc_deadman.owner_tgid != task_tgid(current)) {
		ret = -EBUSY;
	} else if (!ktime_before(ktime_get_boottime(), uwcc_deadman.deadline)) {
		old_pid = uwcc_deadman_clear_owner_locked();
		uwcc_deadman.armed = false;
		uwcc_deadman.tripped = true;
		uwcc_deadman_schedule_restore_locked(false, 0);
		ret = -ESTALE;
	} else if (out_owner_gen) {
		*out_owner_gen = uwcc_deadman.owner_generation;
	}
	spin_unlock(&uwcc_deadman_lock);
	put_pid(old_pid);
	return ret;
}

static void uwcc_deadman_abort_claim(struct uwcc_file_ctx *ctx, u64 issued_gen)
{
	struct pid *old_pid = NULL;

	spin_lock(&uwcc_deadman_lock);
	if (uwcc_deadman.armed && uwcc_deadman.owner_ctx == ctx &&
	    uwcc_deadman.owner_generation == issued_gen) {
		old_pid = uwcc_deadman_clear_owner_locked();
		uwcc_deadman.armed = false;
		uwcc_deadman.tripped = true;
		uwcc_deadman_schedule_restore_locked(false, 0);
	}
	spin_unlock(&uwcc_deadman_lock);
	put_pid(old_pid);
}

static int uwcc_deadman_ioctl_heartbeat(struct uwcc_file_ctx *ctx,
					struct uwcc_heartbeat *hb)
{
	u32 eff_timeout_ms;
	bool is_claim;
	struct pid *old_pid = NULL;
	ktime_t now;
	ktime_t new_deadline;
	int ret = 0;

	if (!ctx || !hb)
		return -EINVAL;
	if (!uwcc_rs_is_ready())
		return -ENODEV;
	if ((hb->flags & ~UWCC_HB_CLAIM) != 0U)
		return -EINVAL;

	if (hb->timeout_ms == 0U) {
		eff_timeout_ms = UWCC_DEADMAN_DEFAULT_MS;
	} else if (hb->timeout_ms < UWCC_DEADMAN_MIN_MS ||
		   hb->timeout_ms > UWCC_DEADMAN_MAX_MS) {
		return -EINVAL;
	} else {
		eff_timeout_ms = hb->timeout_ms;
	}

	is_claim = (hb->flags & UWCC_HB_CLAIM) != 0U;

	spin_lock(&uwcc_deadman_lock);
	now = ktime_get_boottime();
	new_deadline = ktime_add_ms(now, eff_timeout_ms);
	if (uwcc_deadman.suspending || uwcc_deadman.rebooting || uwcc_deadman.shutting_down) {
		ret = -EBUSY;
	} else if (is_claim) {
		/*
		 * C03: CLAIM is kernel-issued. Caller MUST pass owner_generation == 0;
		 * kernel issues a monotonic token bound to ctx and returns it via _IOWR.
		 */
		if (hb->owner_generation != 0ULL || hb->seq == U64_MAX) {
			ret = -EINVAL;
		} else if (uwcc_deadman.restore_pending) {
			ret = -EAGAIN;
		} else if (uwcc_deadman.armed && !uwcc_deadman.tripped) {
			if (!ktime_before(now, uwcc_deadman.deadline)) {
				old_pid = uwcc_deadman_clear_owner_locked();
				uwcc_deadman.armed = false;
				uwcc_deadman.tripped = true;
				uwcc_deadman_schedule_restore_locked(false, 0);
				ret = -ESTALE;
			} else {
				/* Active owner MUST renew via HEARTBEAT, not repeated CLAIM. */
				ret = -EBUSY;
			}
		} else if (uwcc_deadman.owner_generation >= (U64_MAX - 1ULL)) {
			/* Prevent token wraparound / exhaustion. */
			ret = -EINVAL;
		} else {
			/* UCC-02: Bind dead-man ownership to both file context and claiming process TGID. */
			old_pid = uwcc_deadman_clear_owner_locked();
			uwcc_deadman.owner_generation += 1ULL;
			uwcc_deadman.owner_ctx = ctx;
			uwcc_deadman.owner_tgid = get_pid(task_tgid(current));
			uwcc_deadman.last_seq = hb->seq;
			uwcc_deadman.timeout_ms = eff_timeout_ms;
			uwcc_deadman.deadline = new_deadline;
			uwcc_deadman.scheduled_deadline = new_deadline;
			uwcc_deadman.armed = true;
			uwcc_deadman.tripped = false;
			uwcc_deadman.backoff_step = 0;
			hb->owner_generation = uwcc_deadman.owner_generation;
			mod_delayed_work(UWCC_SYSTEM_WQ, &uwcc_deadman_work,
					 msecs_to_jiffies(eff_timeout_ms));
		}
	} else {
		if (uwcc_deadman.tripped || uwcc_deadman.restore_pending) {
			ret = -ESTALE;
		} else if (!uwcc_deadman.armed) {
			ret = -EPIPE;
		} else if (uwcc_deadman.owner_ctx != ctx ||
			   uwcc_deadman.owner_tgid != task_tgid(current) ||
			   hb->owner_generation == 0ULL ||
			   hb->owner_generation != uwcc_deadman.owner_generation) {
			/* UCC-02: Reject inherited/passed fd or foreign TGID heartbeat renewal. */
			ret = -ESTALE;
		} else if (!ktime_before(now, uwcc_deadman.deadline)) {
			old_pid = uwcc_deadman_clear_owner_locked();
			uwcc_deadman.armed = false;
			uwcc_deadman.tripped = true;
			uwcc_deadman_schedule_restore_locked(false, 0);
			ret = -ESTALE;
		} else if (hb->seq == U64_MAX || hb->seq <= uwcc_deadman.last_seq) {
			ret = -EINVAL;
		} else {
			uwcc_deadman.last_seq = hb->seq;
			uwcc_deadman.timeout_ms = eff_timeout_ms;
			uwcc_deadman.deadline = new_deadline;
			/* Only re-arm timer eagerly if deadline shortened; work_fn lazily reschedules otherwise. */
			if (ktime_before(new_deadline, uwcc_deadman.scheduled_deadline)) {
				uwcc_deadman.scheduled_deadline = new_deadline;
				mod_delayed_work(UWCC_SYSTEM_WQ, &uwcc_deadman_work,
						 msecs_to_jiffies(eff_timeout_ms));
			}
		}
	}
	spin_unlock(&uwcc_deadman_lock);
	put_pid(old_pid);

	return ret;
}

static bool uwcc_deadman_is_quiescing(void)
{
	bool quiescing;

	spin_lock(&uwcc_deadman_lock);
	quiescing = uwcc_deadman.suspending || uwcc_deadman.rebooting ||
		    uwcc_deadman.shutting_down;
	spin_unlock(&uwcc_deadman_lock);
	return quiescing;
}

int uwcc_acpi_smrw(u16 offset, u16 len, u8 *out_buf)
{
	union acpi_object arg;
	struct acpi_object_list params;
	u16 pos;
	int ret = 0;

	if (!out_buf || len == 0 || len > UWCC_SMRW_MAX_LEN)
		return -EINVAL;
	if ((u32)offset + (u32)len > UWCC_SMRW_TABLE_LIMIT)
		return -ERANGE;

	if (mutex_lock_interruptible(&uwcc_ec_lock))
		return -ERESTARTSYS;

	if (uwcc_deadman_is_quiescing()) {
		mutex_unlock(&uwcc_ec_lock);
		return -EBUSY;
	}

	if (!uwcc_acpi_handle || !uwcc_smrw_handle) {
		mutex_unlock(&uwcc_ec_lock);
		return -ENODEV;
	}

	memset(out_buf, 0, len);

	/*
	 * Uniwill INOU0000 Method(SMRW, 1) accepts a single ACPI_TYPE_BUFFER:
	 *   buf[0] = 0xBB (read DWord from active GFID power table)
	 *   buf[1] = 8-bit byte offset (REOF)
	 *   buf[2..63] = 0
	 * and returns a 32-bit integer (or buffer on alternate firmware).
	 * 64-byte zero-padded input buffer (protected by uwcc_ec_lock) prevents AE_AML_BUFFER_LIMIT.
	 */
	memset(uwcc_smrw_req_buf, 0, sizeof(uwcc_smrw_req_buf));
	uwcc_smrw_req_buf[0] = 0xBB;

	arg.type = ACPI_TYPE_BUFFER;
	arg.buffer.length = sizeof(uwcc_smrw_req_buf);
	arg.buffer.pointer = uwcc_smrw_req_buf;

	params.count = 1;
	params.pointer = &arg;

	for (pos = 0; pos < len; ) {
		union {
			union acpi_object obj;
			u8 raw[sizeof(union acpi_object) + UWCC_SMRW_MAX_LEN];
		} resp_buf;
		struct acpi_buffer output = { sizeof(resp_buf), &resp_buf };
		bool allocated = false;
		union acpi_object *obj;
		acpi_status status;
		u16 cur_off = offset + pos;

		uwcc_smrw_req_buf[1] = (u8)cur_off;

		status = acpi_evaluate_object(uwcc_smrw_handle, NULL, &params, &output);
		if (status == AE_BUFFER_OVERFLOW) {
			output.length = ACPI_ALLOCATE_BUFFER;
			output.pointer = NULL;
			allocated = true;
			status = acpi_evaluate_object(uwcc_smrw_handle, NULL, &params, &output);
		}
		if (ACPI_FAILURE(status) || !output.pointer) {
			if (allocated)
				ACPI_FREE(output.pointer);
			ret = -EIO;
			break;
		}

		obj = (union acpi_object *)output.pointer;
		if (obj->type == ACPI_TYPE_INTEGER) {
			__le32 dword = cpu_to_le32((u32)(obj->integer.value & 0xFFFFFFFFULL));
			size_t chunk = min_t(size_t, 4U, (size_t)(len - pos));

			memcpy(out_buf + pos, &dword, chunk);
			if (allocated)
				ACPI_FREE(output.pointer);
			pos += (u16)chunk;
		} else if (obj->type == ACPI_TYPE_BUFFER && obj->buffer.pointer) {
			size_t copy_len = min_t(size_t, (size_t)(len - pos),
						(size_t)obj->buffer.length);

			if (copy_len == 0) {
				if (allocated)
					ACPI_FREE(output.pointer);
				ret = -EPROTO;
				break;
			}
			memcpy(out_buf + pos, obj->buffer.pointer, copy_len);
			if (allocated)
				ACPI_FREE(output.pointer);
			pos += (u16)copy_len;
		} else {
			if (allocated)
				ACPI_FREE(output.pointer);
			ret = -EPROTO;
			break;
		}
	}

	if (ret != 0)
		memset(out_buf, 0, len);

	mutex_unlock(&uwcc_ec_lock);
	return ret;
}

int uwcc_acpi_pwup(u32 enable, u32 level)
{
	union acpi_object arg;
	struct acpi_object_list params;
	acpi_status status;
	int ret = 0;

	if (enable > 1U || level > UWCC_PWUP_MAX_LEVEL)
		return -EINVAL;
	if (enable == 0U && level != 0U)
		return -EINVAL;
	if (enable == 1U && level == 0U)
		return -EINVAL;

	if (mutex_lock_interruptible(&uwcc_ec_lock))
		return -ERESTARTSYS;

	if (uwcc_deadman_is_quiescing()) {
		mutex_unlock(&uwcc_ec_lock);
		return -EBUSY;
	}

	if (!uwcc_acpi_handle || !uwcc_pwup_handle) {
		mutex_unlock(&uwcc_ec_lock);
		return -ENODEV;
	}

	/* Uniwill INOU0000 Method(PWUP, 1) takes 1 integer and notifies NPCF & dGPU. */
	arg.type = ACPI_TYPE_INTEGER;
	arg.integer.value = enable ? (u64)level : 0ULL;

	params.count = 1;
	params.pointer = &arg;

	status = acpi_evaluate_object(uwcc_pwup_handle, NULL, &params, NULL);
	if (ACPI_FAILURE(status))
		ret = -EIO;

	mutex_unlock(&uwcc_ec_lock);
	return ret;
}

int uwcc_acpi_gpu_power(u32 op, u32 value)
{
	union acpi_object arg;
	struct acpi_object_list params;
	const acpi_handle *method_handle;
	acpi_status status;
	int ret = 0;

	if (op == UWCC_GPU_POWER_OP_BASE_TGP) {
		if (value > UWCC_PWBT_MAX_WATTS)
			return -EINVAL;
		method_handle = &uwcc_pwbt_handle;
	} else if (op == UWCC_GPU_POWER_OP_DYNAMIC_BOOST) {
		if (value > UWCC_PWDB_MAX_WATTS)
			return -EINVAL;
		method_handle = &uwcc_pwdb_handle;
	} else {
		return -EINVAL;
	}

	if (mutex_lock_interruptible(&uwcc_ec_lock))
		return -ERESTARTSYS;

	if (uwcc_deadman_is_quiescing()) {
		mutex_unlock(&uwcc_ec_lock);
		return -EBUSY;
	}

	if (!uwcc_acpi_handle || !*method_handle) {
		mutex_unlock(&uwcc_ec_lock);
		return -ENODEV;
	}

	arg.type = ACPI_TYPE_INTEGER;
	arg.integer.value = (u64)value;
	params.count = 1;
	params.pointer = &arg;

	status = acpi_evaluate_object(*method_handle, NULL, &params, NULL);
	if (ACPI_FAILURE(status))
		ret = -EIO;

	mutex_unlock(&uwcc_ec_lock);
	return ret;
}

static int uwcc_acpi_mux_get_locked(u32 *out_active_gpu, u32 *out_boot_mode)
{
	union acpi_object arg;
	struct acpi_object_list params;
	unsigned long long active_val = 0;
	unsigned long long mode_val = 0;
	unsigned long long blsc_val = 0;
	acpi_status status;

	if (uwcc_mux_backend == UWCC_MUX_BACKEND_ACPI_METHODS) {
		if (!uwcc_mux_handle || !uwcc_mxds_handle || !uwcc_mxdm_handle)
			return -ENODEV;

		arg.type = ACPI_TYPE_INTEGER;
		arg.integer.value = 0ULL;
		params.count = 1;
		params.pointer = &arg;

		if (out_active_gpu) {
			status = acpi_evaluate_integer(uwcc_mxds_handle, NULL, &params, &active_val);
			if (ACPI_FAILURE(status))
				return -EIO;
			*out_active_gpu = (u32)(active_val & 0x0FU);
		}

		if (out_boot_mode) {
			status = acpi_evaluate_integer(uwcc_mxdm_handle, NULL, &params, &mode_val);
			if (ACPI_FAILURE(status))
				return -EIO;
			*out_boot_mode = (u32)(mode_val & 0x07U);
		}

		return 0;
	}

	if (uwcc_mux_backend == UWCC_MUX_BACKEND_DSDT_TPNV) {
		if (!uwcc_dpmf_handle)
			return -ENODEV;

		status = acpi_evaluate_integer(uwcc_dpmf_handle, NULL, NULL, &mode_val);
		if (ACPI_FAILURE(status))
			return -EIO;

		{
			u32 mode = (u32)(mode_val & 0x07U);

			if (out_boot_mode)
				*out_boot_mode = mode;
			if (out_active_gpu) {
				if (mode == UWCC_MUX_MODE_DGPU_ONLY)
					*out_active_gpu = UWCC_MUX_ACTIVE_DGPU;
				else if (mode == UWCC_MUX_MODE_IGPU_ONLY)
					*out_active_gpu = UWCC_MUX_ACTIVE_IGPU;
				else if (uwcc_blsc_handle &&
					 ACPI_SUCCESS(acpi_evaluate_integer(uwcc_blsc_handle, NULL, NULL, &blsc_val)))
					*out_active_gpu = blsc_val ? UWCC_MUX_ACTIVE_DGPU : UWCC_MUX_ACTIVE_IGPU;
				else
					*out_active_gpu = UWCC_MUX_ACTIVE_UNKNOWN;
			}
		}
		return 0;
	}

	return -ENODEV;
}

int uwcc_acpi_mux_get(u32 *out_active_gpu, u32 *out_boot_mode)
{
	int ret;

	if (!out_active_gpu || !out_boot_mode)
		return -EINVAL;

	if (mutex_lock_interruptible(&uwcc_ec_lock))
		return -ERESTARTSYS;

	ret = uwcc_acpi_mux_get_locked(out_active_gpu, out_boot_mode);
	mutex_unlock(&uwcc_ec_lock);
	return ret;
}

int uwcc_acpi_mux_set(u32 boot_mode)
{
	union acpi_object arg;
	struct acpi_object_list params;
	unsigned long long result = 0;
	u32 prev_mode = UWCC_MUX_MODE_UNKNOWN;
	acpi_status status;

	if (boot_mode < UWCC_MUX_MODE_IGPU_ONLY || boot_mode > UWCC_MUX_MODE_DYNAMIC)
		return -EINVAL;

	if (mutex_lock_interruptible(&uwcc_ec_lock))
		return -ERESTARTSYS;

	if (uwcc_deadman_is_quiescing()) {
		mutex_unlock(&uwcc_ec_lock);
		return -EBUSY;
	}

	if (uwcc_mux_backend == UWCC_MUX_BACKEND_NONE) {
		mutex_unlock(&uwcc_ec_lock);
		return -ENODEV;
	}

	/*
	 * AMI SW SMI 0xB8 (both via SSDT MXDM and direct DSDT TPNV fallback) toggles
	 * TpvSetup[0] (pending-change flag) back to 0 if invoked a second time with the
	 * already-staged mode in the same boot, cancelling the pending MUX switch.
	 * Guard both backends idempotently so repeated calls with the same target are
	 * safe no-ops and preserve the armed transition and cold-reboot flag.
	 */
	if (uwcc_mux_staged_mode == boot_mode) {
		int ret = uwcc_mux_staged_uncertain ? -EIO : 0;

		mutex_unlock(&uwcc_ec_lock);
		return ret;
	}

	{
		int prev_ret = uwcc_acpi_mux_get_locked(NULL, &prev_mode);

		if (prev_ret)
			pr_warn("uwcc_rs: failed to read previous MUX mode (%d), conservatively marking cold reboot pending\n",
				prev_ret);
	}
	if (uwcc_mux_staged_mode == UWCC_MUX_MODE_UNKNOWN && prev_mode == boot_mode) {
		mutex_unlock(&uwcc_ec_lock);
		return 0;
	}

	if (uwcc_mux_backend == UWCC_MUX_BACKEND_ACPI_METHODS) {
		if (!uwcc_mux_handle || !uwcc_mxds_handle || !uwcc_mxdm_handle) {
			mutex_unlock(&uwcc_ec_lock);
			return -ENODEV;
		}

		/*
		 * Call MXDM(boot_mode) to persist the BIOS MUX mode via SMI 0xB8 for next reboot.
		 * Never invokes live MXDS GPIO switching to avoid blank-screen/display-link races.
		 */
		arg.type = ACPI_TYPE_INTEGER;
		arg.integer.value = (u64)(boot_mode & 0x07U);
		params.count = 1;
		params.pointer = &arg;

		status = acpi_evaluate_integer(uwcc_mxdm_handle, NULL, &params, &result);
		if (ACPI_FAILURE(status)) {
			mutex_unlock(&uwcc_ec_lock);
			return -EIO;
		}
		if (result == 0ULL) {
			mutex_unlock(&uwcc_ec_lock);
			return -EOPNOTSUPP;
		}

		uwcc_mux_staged_mode = boot_mode;
		uwcc_mux_staged_uncertain = false;
		atomic_set(&uwcc_mux_cold_reboot_pending, (prev_mode != boot_mode) ? 1 : 0);

		mutex_unlock(&uwcc_ec_lock);
		return 0;
	}

	if (uwcc_mux_backend == UWCC_MUX_BACKEND_DSDT_TPNV) {
#ifdef CONFIG_X86
		unsigned long long vend_val = 0;
		unsigned long long dpmf_val = 0;
		unsigned long long sdmf_after = 0;
		void __iomem *tpnv;
		u16 mem_vend;
		u8 mem_dpmf;

		if (security_locked_down(LOCKDOWN_DEV_MEM) ||
		    security_locked_down(LOCKDOWN_IOPORT)) {
			mutex_unlock(&uwcc_ec_lock);
			return -EPERM;
		}

		if (!uwcc_vend_handle || !uwcc_dpmf_handle || !uwcc_sdmf_handle ||
		    !uwcc_tpnv_phys || uwcc_tpnv_len < UWCC_TPNV_MIN_LEN) {
			mutex_unlock(&uwcc_ec_lock);
			return -ENODEV;
		}

		if (region_intersects((resource_size_t)uwcc_tpnv_phys,
				      (resource_size_t)uwcc_tpnv_len,
				      IORESOURCE_SYSTEM_RAM,
				      IORES_DESC_NONE) != REGION_DISJOINT) {
			mutex_unlock(&uwcc_ec_lock);
			pr_warn("uwcc_rs: refusing DSDT TPNV write overlapping System RAM\n");
			return -EPERM;
		}

		if (ACPI_FAILURE(acpi_evaluate_integer(uwcc_vend_handle, NULL, NULL, &vend_val)) ||
		    ACPI_FAILURE(acpi_evaluate_integer(uwcc_dpmf_handle, NULL, NULL, &dpmf_val))) {
			mutex_unlock(&uwcc_ec_lock);
			return -EIO;
		}

		tpnv = acpi_os_map_iomem(uwcc_tpnv_phys, uwcc_tpnv_len);
		if (!tpnv) {
			mutex_unlock(&uwcc_ec_lock);
			return -ENOMEM;
		}

		mem_vend = (u16)readb(tpnv + UWCC_TPNV_OFF_VEND) |
			   ((u16)readb(tpnv + UWCC_TPNV_OFF_VEND + 1) << 8);
		mem_dpmf = readb(tpnv + UWCC_TPNV_OFF_DPMF);
		if (mem_vend != (u16)(vend_val & 0xFFFFU) ||
		    mem_dpmf != (u8)(dpmf_val & 0xFFU)) {
			acpi_os_unmap_iomem(tpnv, uwcc_tpnv_len);
			mutex_unlock(&uwcc_ec_lock);
			pr_warn("uwcc_rs: DSDT TPNV layout mismatch before SDMF write\n");
			return -EIO;
		}

		writeb((u8)(boot_mode & 0x07U), tpnv + UWCC_TPNV_OFF_SDMF);
		wmb();
		acpi_os_unmap_iomem(tpnv, uwcc_tpnv_len);

		/* Mirror vendor SSDT25 MXDM(): persist SDMF via AMI SW SMI 0xB8 on port 0xB2. */
		outb((u8)UWCC_AMI_SWSMI_MUX_CMD, UWCC_AMI_SWSMI_PORT);

		if (ACPI_FAILURE(acpi_evaluate_integer(uwcc_sdmf_handle, NULL, NULL, &sdmf_after)) ||
		    (u32)(sdmf_after & 0x07U) != (boot_mode & 0x07U)) {
			/*
			 * SW SMI 0xB8 has already fired; record the staged mode and cold-reboot
			 * flag so retries cannot resend the SMI for the same boot_mode and
			 * clear TpvSetup[0] (pending-change flag).
			 */
			uwcc_mux_staged_mode = boot_mode;
			uwcc_mux_staged_uncertain = true;
			atomic_set(&uwcc_mux_cold_reboot_pending, (prev_mode != boot_mode) ? 1 : 0);
			mutex_unlock(&uwcc_ec_lock);
			pr_warn("uwcc_rs: SDMF readback mismatch/error after SW SMI 0xB8; staged mode recorded\n");
			return -EIO;
		}

		uwcc_mux_staged_mode = boot_mode;
		uwcc_mux_staged_uncertain = false;
		atomic_set(&uwcc_mux_cold_reboot_pending, (prev_mode != boot_mode) ? 1 : 0);

		mutex_unlock(&uwcc_ec_lock);
		return 0;
#else
		mutex_unlock(&uwcc_ec_lock);
		return -EOPNOTSUPP;
#endif
	}

	mutex_unlock(&uwcc_ec_lock);
	return -ENODEV;
}

/* --------------------------------------------------------------------------
 * Modern struct wmi_driver bridge -> Rust ring buffer
 * -------------------------------------------------------------------------- */

#if IS_ENABLED(CONFIG_ACPI_WMI)
static void uwcc_wmi_notify(struct wmi_device *wdev, union acpi_object *obj)
{
	u32 code = 0;
	u32 payload = 0;

	(void)wdev;

	if (!obj)
		return;

	if (obj->type == ACPI_TYPE_INTEGER) {
		code = (u32)(obj->integer.value & 0xFFFFFFFFULL);
		payload = (u32)((obj->integer.value >> 32) & 0xFFFFFFFFULL);
	} else if (obj->type == ACPI_TYPE_BUFFER &&
		   obj->buffer.pointer && obj->buffer.length >= 4) {
		code = get_unaligned_le32(obj->buffer.pointer);
		if (obj->buffer.length >= 8)
			payload = get_unaligned_le32(obj->buffer.pointer + 4);
	} else {
		return;
	}

	uwcc_rs_on_wmi_event(code, payload);
}

static const struct wmi_device_id uwcc_wmi_id_table[] = {
	{ UWCC_WMI_EVENT_GUID, NULL },
	{ }
};
MODULE_DEVICE_TABLE(wmi, uwcc_wmi_id_table);

static int uwcc_wmi_probe(struct wmi_device *wdev, const void *context)
{
	(void)wdev;
	(void)context;

	atomic_inc(&uwcc_wmi_bound);
	return 0;
}

static void uwcc_wmi_remove(struct wmi_device *wdev)
{
	(void)wdev;

	atomic_dec(&uwcc_wmi_bound);
}

static struct wmi_driver uwcc_wmi_driver = {
	.driver = {
		.name = "uwcc_wmi",
	},
	.id_table = uwcc_wmi_id_table,
	.probe = uwcc_wmi_probe,
	.remove = uwcc_wmi_remove,
	.notify = uwcc_wmi_notify,
	.no_singleton = true,
};
#endif

/* --------------------------------------------------------------------------
 * /dev/uwcc miscdevice with full file_operations delegating to Rust
 * -------------------------------------------------------------------------- */

struct uwcc_file_ctx {
	struct mutex read_lock;
	struct mutex fan_lock;
	atomic64_t read_seq;
	atomic_t fan_touched;
};

static int uwcc_dev_open(struct inode *inode, struct file *filp)
{
	struct uwcc_file_ctx *ctx;

	if (!uwcc_rs_is_ready())
		return -ENODEV;

	ctx = kzalloc(sizeof(*ctx), GFP_KERNEL);
	if (!ctx)
		return -ENOMEM;

	mutex_init(&ctx->read_lock);
	mutex_init(&ctx->fan_lock);
	atomic64_set(&ctx->read_seq, (s64)uwcc_rs_wmi_open_cursor());
	atomic_set(&ctx->fan_touched, 0);
	filp->private_data = ctx;

	return nonseekable_open(inode, filp);
}

static int uwcc_dev_release(struct inode *inode, struct file *filp)
{
	struct uwcc_file_ctx *ctx = filp->private_data;
	bool was_deadman_owner = false;
	bool legacy_last_writer = false;

	(void)inode;

	if (ctx) {
		struct pid *old_pid = NULL;

		spin_lock(&uwcc_deadman_lock);
		if (uwcc_deadman.owner_ctx == ctx) {
			old_pid = uwcc_deadman_clear_owner_locked();
			uwcc_deadman.armed = false;
			uwcc_deadman.tripped = true;
			uwcc_deadman.restore_pending = true;
			uwcc_deadman.restore_only_if_idle = false;
			uwcc_deadman.restore_epoch++;
			was_deadman_owner = true;
		}
		spin_unlock(&uwcc_deadman_lock);
		put_pid(old_pid);

		if (atomic_read(&ctx->fan_touched) &&
		    atomic_dec_and_test(&uwcc_fan_writers)) {
			spin_lock(&uwcc_deadman_lock);
			if (!uwcc_deadman.armed)
				legacy_last_writer = true;
			spin_unlock(&uwcc_deadman_lock);
		}

		if (was_deadman_owner)
			uwcc_deadman_trigger_restore_nonblocking(false);
		else if (legacy_last_writer)
			uwcc_deadman_trigger_restore_nonblocking(true);

		mutex_destroy(&ctx->fan_lock);
		mutex_destroy(&ctx->read_lock);
		kfree(ctx);
		filp->private_data = NULL;
	}
	return 0;
}

static long uwcc_dev_ioctl(struct file *filp, unsigned int cmd, unsigned long arg)
{
	void __user *argp = (void __user *)arg;
	bool writable = (filp->f_mode & FMODE_WRITE) != 0;
	int ret;

	switch (cmd) {
	case UWCC_IOC_GET_INFO: {
		struct uwcc_info info;

		memset(&info, 0, sizeof(info));
		ret = uwcc_rs_ioctl_get_info(&info);
		if (ret)
			return ret;
#if IS_ENABLED(CONFIG_ACPI_WMI)
		if (uwcc_wmi_registered && atomic_read(&uwcc_wmi_bound) > 0)
			info.flags |= UWCC_FLAG_HAS_WMI_EVENTS;
		else
			info.flags &= ~UWCC_FLAG_HAS_WMI_EVENTS;
#endif
		if (copy_to_user(argp, &info, sizeof(info)))
			return -EFAULT;
		return 0;
	}

	case UWCC_IOC_EC_READ: {
		struct uwcc_ec_reg reg;

		if (copy_from_user(&reg, argp, sizeof(reg)))
			return -EFAULT;
		ret = uwcc_rs_ioctl_ec_read(&reg);
		if (ret)
			return ret;
		if (copy_to_user(argp, &reg, sizeof(reg)))
			return -EFAULT;
		return 0;
	}

	case UWCC_IOC_EC_WRITE: {
		struct uwcc_file_ctx *ctx = filp->private_data;
		struct uwcc_ec_reg reg;
		bool sys_admin;
		u64 expected_gen = 0ULL;

		if (!writable)
			return -EPERM;
		sys_admin = capable(CAP_SYS_ADMIN);
		if (!sys_admin)
			return -EPERM;

		if (copy_from_user(&reg, argp, sizeof(reg)))
			return -EFAULT;
		if (uwcc_ec_write_is_manual_fan(reg.addr, reg.val)) {
			ret = uwcc_deadman_check_manual_fan_write(ctx, reg.addr, reg.val,
								  &expected_gen);
			if (ret)
				return ret;
		}
		/*
		 * Serialize first manual fan-register claim per fd with ctx->fan_lock so
		 * concurrent ioctl() calls on the same fd cannot race on fan_touched
		 * rollback, and uwcc_fan_writers is already > 0 before the EC write.
		 */
		if (ctx && uwcc_ec_write_is_manual_fan(reg.addr, reg.val) &&
		    !uwcc_ec_write_is_safe_fan_auto(reg.addr, reg.val) &&
		    atomic_read_acquire(&ctx->fan_touched) == 0) {
			if (mutex_lock_interruptible(&ctx->fan_lock))
				return -ERESTARTSYS;
			if (atomic_read(&ctx->fan_touched) == 0) {
				atomic_inc(&uwcc_fan_writers);
				ret = uwcc_rs_ioctl_ec_write(ctx, expected_gen, &reg,
							     writable, sys_admin);
				if (ret == 0) {
					atomic_set_release(&ctx->fan_touched, 1);
				} else if (atomic_dec_and_test(&uwcc_fan_writers)) {
					/*
					 * Skip idle restore if validation failed before touching EC
					 * or if a dead-man lease is actively armed (avoid false -ESTALE).
					 */
					bool should_restore = false;
					if (ret != -EINVAL && ret != -EACCES &&
					    ret != -EPERM && ret != -EFAULT &&
					    ret != -EBUSY && ret != -ESTALE &&
					    ret != -EPIPE && ret != -ERESTARTSYS) {
						spin_lock(&uwcc_deadman_lock);
						should_restore = !uwcc_deadman.armed &&
								 !uwcc_deadman.suspending && !uwcc_deadman.rebooting &&
								 !uwcc_deadman.shutting_down;
						spin_unlock(&uwcc_deadman_lock);
					}
					if (should_restore)
						uwcc_deadman_trigger_restore_nonblocking(true);
				}
				mutex_unlock(&ctx->fan_lock);
				return ret;
			}
			mutex_unlock(&ctx->fan_lock);
		}
		return uwcc_rs_ioctl_ec_write(ctx, expected_gen, &reg, writable, sys_admin);
	}

	case UWCC_IOC_SMRW: {
		struct uwcc_smrw smrw;

		if (copy_from_user(&smrw, argp, sizeof(smrw)))
			return -EFAULT;
		ret = uwcc_rs_ioctl_smrw(&smrw);
		if (ret)
			return ret;
		if (copy_to_user(argp, &smrw, sizeof(smrw)))
			return -EFAULT;
		return 0;
	}

	case UWCC_IOC_PWUP: {
		struct uwcc_pwup pwup;
		bool sys_admin;

		if (!writable)
			return -EPERM;
		sys_admin = capable(CAP_SYS_ADMIN);
		if (!sys_admin)
			return -EPERM;
		if (copy_from_user(&pwup, argp, sizeof(pwup)))
			return -EFAULT;
		return uwcc_rs_ioctl_pwup(&pwup, writable, sys_admin);
	}

	case UWCC_IOC_GPU_POWER: {
		struct uwcc_gpu_power req;
		bool sys_admin;

		if (!writable)
			return -EPERM;
		sys_admin = capable(CAP_SYS_ADMIN);
		if (!sys_admin)
			return -EPERM;
		if (copy_from_user(&req, argp, sizeof(req)))
			return -EFAULT;
		return uwcc_rs_ioctl_gpu_power(&req, writable, sys_admin);
	}

	case UWCC_IOC_MUX_GET: {
		struct uwcc_mux_state st;

		memset(&st, 0, sizeof(st));
		ret = uwcc_rs_ioctl_mux_get(&st);
		if (ret)
			return ret;
		if (copy_to_user(argp, &st, sizeof(st)))
			return -EFAULT;
		return 0;
	}

	case UWCC_IOC_MUX_SET: {
		struct uwcc_mux_state req;
		bool sys_admin;

		if (!writable)
			return -EPERM;
		sys_admin = capable(CAP_SYS_ADMIN);
		if (!sys_admin)
			return -EPERM;
		if (copy_from_user(&req, argp, sizeof(req)))
			return -EFAULT;
		return uwcc_rs_ioctl_mux_set(&req, writable, sys_admin);
	}

	case UWCC_IOC_HEARTBEAT: {
		struct uwcc_file_ctx *ctx = filp->private_data;
		struct uwcc_heartbeat hb;

		if (!writable || !capable(CAP_SYS_ADMIN))
			return -EPERM;
		if (copy_from_user(&hb, argp, sizeof(hb)))
			return -EFAULT;
		ret = uwcc_deadman_ioctl_heartbeat(ctx, &hb);
		if (ret)
			return ret;
		if ((hb.flags & UWCC_HB_CLAIM) != 0U && copy_to_user(argp, &hb, sizeof(hb))) {
			uwcc_deadman_abort_claim(ctx, hb.owner_generation);
			return -EFAULT;
		}
		return 0;
	}

	default:
		return -ENOTTY;
	}
}

static ssize_t uwcc_dev_read(struct file *filp, char __user *buf,
			     size_t count, loff_t *ppos)
{
	struct uwcc_file_ctx *ctx = filp->private_data;
	struct uwcc_wmi_event ev;
	u64 cur_seq, next_seq = 0, skipped = 0;
	int ret;

	(void)ppos;

	if (!ctx)
		return -EINVAL;

	if (count < sizeof(ev))
		return -EINVAL;

	for (;;) {
		int peek_ret;

		if (mutex_lock_interruptible(&ctx->read_lock))
			return -ERESTARTSYS;

		cur_seq = (u64)atomic64_read(&ctx->read_seq);

		peek_ret = uwcc_rs_wmi_peek(cur_seq, &ev, &next_seq, &skipped);
		if (peek_ret > 0) {
			if (copy_to_user(buf, &ev, sizeof(ev))) {
				mutex_unlock(&ctx->read_lock);
				return -EFAULT;
			}

			if ((u64)(next_seq - cur_seq) > 0ULL &&
			    (u64)(next_seq - cur_seq) <= (1ULL << 63))
				atomic64_set(&ctx->read_seq, (s64)next_seq);

			mutex_unlock(&ctx->read_lock);

			if (skipped > 0)
				pr_warn_ratelimited("uwcc_rs: WMI reader overrun, skipped %llu events\n",
						    (unsigned long long)skipped);

			return (ssize_t)sizeof(ev);
		}

		mutex_unlock(&ctx->read_lock);

		if (peek_ret == -1)
			return 0;
		if (peek_ret < -1)
			return peek_ret;

		if (filp->f_flags & O_NONBLOCK)
			return -EAGAIN;

		ret = wait_event_interruptible(uwcc_wmi_wq,
					       uwcc_rs_wmi_has_data_or_shutdown_at(cur_seq));
		if (ret)
			return -ERESTARTSYS;
	}
}

static __poll_t uwcc_dev_poll(struct file *filp, struct poll_table_struct *wait)
{
	struct uwcc_file_ctx *ctx = filp->private_data;
	__poll_t mask = 0;
	u64 cur_seq;
	int state;

	if (!ctx)
		return EPOLLERR;

	poll_wait(filp, &uwcc_wmi_wq, wait);

	cur_seq = (u64)atomic64_read(&ctx->read_seq);

	state = uwcc_rs_wmi_poll_state(cur_seq);
	if (state > 0)
		mask |= EPOLLIN | EPOLLRDNORM;
	else if (state < 0)
		mask |= EPOLLHUP;

	return mask;
}

static const struct file_operations uwcc_fops = {
	.owner = THIS_MODULE,
	.open = uwcc_dev_open,
	.release = uwcc_dev_release,
	.unlocked_ioctl = uwcc_dev_ioctl,
	.compat_ioctl = compat_ptr_ioctl,
	.read = uwcc_dev_read,
	.poll = uwcc_dev_poll,
};

static struct miscdevice uwcc_miscdev = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = UWCC_DEVICE_NAME,
	.fops = &uwcc_fops,
	.mode = 0600,
};

int uwcc_misc_register(void)
{
	int ret;

	if (uwcc_misc_registered)
		return 0;

	ret = misc_register(&uwcc_miscdev);
	if (ret == 0)
		uwcc_misc_registered = true;

	return ret;
}

void uwcc_misc_deregister(void)
{
	if (uwcc_misc_registered) {
		misc_deregister(&uwcc_miscdev);
		uwcc_misc_registered = false;
	}
}

/* --------------------------------------------------------------------------
 * Native hwmon (/sys/class/hwmon/hwmonX) — strictly EC-backed, D3cold-safe
 * -------------------------------------------------------------------------- */

static const char *const uwcc_temp_labels[] = {
	"CPU (EC)",
	"GPU (EC)",
};

static const char *const uwcc_fan_labels[] = {
	"CPU Fan",
	"GPU Fan",
};

static umode_t uwcc_hwmon_is_visible(const void *drvdata,
				     enum hwmon_sensor_types type,
				     u32 attr, int channel)
{
	(void)drvdata;

	switch (type) {
	case hwmon_temp:
		if (channel >= 0 && channel < 2 &&
		    (attr == hwmon_temp_input || attr == hwmon_temp_label))
			return 0444;
		return 0;
	case hwmon_fan:
		if (channel >= 0 && channel < 2 &&
		    (attr == hwmon_fan_input || attr == hwmon_fan_label))
			return 0444;
		return 0;
	case hwmon_pwm:
		if (channel >= 0 && channel < 2 && attr == hwmon_pwm_input)
			return 0444;
		return 0;
	default:
		return 0;
	}
}

static int uwcc_hwmon_read(struct device *dev, enum hwmon_sensor_types type,
			   u32 attr, int channel, long *val)
{
	struct uwcc_hwmon_cache_entry *entry;
	enum uwcc_hwmon_cache_slot slot;
	u8 hi = 0, lo = 0, hi2 = 0, raw = 0;
	u16 rpm;
	long computed = 0;
	int ret;

	(void)dev;

	if (!val)
		return -EINVAL;
	if (uwcc_deadman_is_quiescing())
		return -EAGAIN;

	switch (type) {
	case hwmon_temp:
		if (attr != hwmon_temp_input)
			return -EOPNOTSUPP;
		if (channel == 0)
			slot = UWCC_CACHE_TEMP0;
		else if (channel == 1)
			slot = UWCC_CACHE_TEMP1;
		else
			return -EINVAL;
		break;

	case hwmon_fan:
		if (attr != hwmon_fan_input)
			return -EOPNOTSUPP;
		if (channel == 0)
			slot = UWCC_CACHE_FAN0;
		else if (channel == 1)
			slot = UWCC_CACHE_FAN1;
		else
			return -EINVAL;
		break;

	case hwmon_pwm:
		if (attr != hwmon_pwm_input)
			return -EOPNOTSUPP;
		if (channel == 0)
			slot = UWCC_CACHE_PWM0;
		else if (channel == 1)
			slot = UWCC_CACHE_PWM1;
		else
			return -EINVAL;
		break;

	default:
		return -EOPNOTSUPP;
	}

	if (uwcc_hwmon_cache_try_get(slot, val, &ret))
		return ret;

	if (mutex_lock_interruptible(&uwcc_ec_lock))
		return -ERESTARTSYS;

	if (uwcc_hwmon_cache_try_get(slot, val, &ret)) {
		mutex_unlock(&uwcc_ec_lock);
		return ret;
	}

	switch (type) {
	case hwmon_temp:
		ret = uwcc_ec_read_locked(channel == 0 ? UWCC_EC_REG_CPU_TEMP : UWCC_EC_REG_GPU_TEMP,
					  &raw);
		if (!ret) {
			if (raw == 0 || raw > UWCC_EC_TEMP_MAX_VALID_C)
				ret = -ENODATA;
			else
				computed = (long)raw * 1000L;
		}
		break;

	case hwmon_fan: {
		u16 reg_hi = (channel == 0) ? UWCC_EC_REG_FAN1_RPM_HI : UWCC_EC_REG_FAN2_RPM_HI;
		u16 reg_lo = (channel == 0) ? UWCC_EC_REG_FAN1_RPM_LO : UWCC_EC_REG_FAN2_RPM_LO;
		unsigned int tries;

		ret = uwcc_ec_read_locked(reg_hi, &hi);
		if (!ret) {
			for (tries = 0; tries < 3; tries++) {
				ret = uwcc_ec_read_locked(reg_lo, &lo);
				if (ret)
					break;
				ret = uwcc_ec_read_locked(reg_hi, &hi2);
				if (ret)
					break;
				if (hi == hi2)
					break;
				hi = hi2;
				ret = -EAGAIN;
			}
		}
		if (!ret) {
			rpm = ((u16)hi << 8) | (u16)lo;
			if (rpm == 0xFFFFU || rpm > UWCC_EC_FAN_MAX_VALID_RPM)
				ret = -ENODATA;
			else
				computed = (long)rpm;
		}
		break;
	}

	case hwmon_pwm:
		ret = uwcc_ec_read_locked(channel == 0 ? UWCC_EC_REG_PWM1 : UWCC_EC_REG_PWM2,
					  &raw);
		if (!ret) {
			if (raw > UWCC_EC_PWM_MAX_RAW) {
				ret = -ENODATA;
			} else {
				/* Scale Uniwill 0..=200 duty cycle to standard Linux hwmon 0..=255 */
				computed = ((long)raw * 255L + 100L) / (long)UWCC_EC_PWM_MAX_RAW;
			}
		}
		break;

	default:
		ret = -EOPNOTSUPP;
		break;
	}

	if (!ret || ret == -ENODATA) {
		ktime_t now = ktime_get_boottime();

		spin_lock(&uwcc_cache_lock);
		entry = &uwcc_hwmon_cache[slot];
		entry->value = computed;
		entry->err = ret;
		entry->last_read = now;
		entry->valid = true;
		spin_unlock(&uwcc_cache_lock);
	} else {
		spin_lock(&uwcc_cache_lock);
		uwcc_hwmon_cache[slot].valid = false;
		spin_unlock(&uwcc_cache_lock);
	}

	if (!ret)
		*val = computed;

	mutex_unlock(&uwcc_ec_lock);
	return ret;
}

static int uwcc_hwmon_read_string(struct device *dev,
				  enum hwmon_sensor_types type,
				  u32 attr, int channel, const char **str)
{
	(void)dev;

	if (!str)
		return -EINVAL;

	if (type == hwmon_temp && attr == hwmon_temp_label &&
	    channel >= 0 && channel < 2) {
		*str = uwcc_temp_labels[channel];
		return 0;
	}

	if (type == hwmon_fan && attr == hwmon_fan_label &&
	    channel >= 0 && channel < 2) {
		*str = uwcc_fan_labels[channel];
		return 0;
	}

	return -EOPNOTSUPP;
}

static const struct hwmon_channel_info *const uwcc_hwmon_info[] = {
	HWMON_CHANNEL_INFO(temp,
			   HWMON_T_INPUT | HWMON_T_LABEL,
			   HWMON_T_INPUT | HWMON_T_LABEL),
	HWMON_CHANNEL_INFO(fan,
			   HWMON_F_INPUT | HWMON_F_LABEL,
			   HWMON_F_INPUT | HWMON_F_LABEL),
	HWMON_CHANNEL_INFO(pwm,
			   HWMON_PWM_INPUT,
			   HWMON_PWM_INPUT),
	NULL
};

static const struct hwmon_ops uwcc_hwmon_ops = {
	.is_visible = uwcc_hwmon_is_visible,
	.read = uwcc_hwmon_read,
	.read_string = uwcc_hwmon_read_string,
};

static const struct hwmon_chip_info uwcc_hwmon_chip_info = {
	.ops = &uwcc_hwmon_ops,
	.info = uwcc_hwmon_info,
};

int uwcc_hwmon_register(void)
{
	struct acpi_device *adev;
	struct device *parent = NULL;
	struct device *hdev;

	if (uwcc_hwmon_dev)
		return 0;

	if (!uwcc_acpi_handle || !uwcc_ecrr_handle)
		return -ENODEV;

	adev = acpi_get_acpi_dev(uwcc_acpi_handle);
	if (adev)
		parent = &adev->dev;

	hdev = hwmon_device_register_with_info(parent, "uwcc", NULL,
					       &uwcc_hwmon_chip_info, NULL);
	if (adev)
		acpi_dev_put(adev);
	if (IS_ERR(hdev))
		return PTR_ERR(hdev);

	uwcc_hwmon_dev = hdev;
	return 0;
}

void uwcc_hwmon_unregister(void)
{
	if (uwcc_hwmon_dev) {
		hwmon_device_unregister(uwcc_hwmon_dev);
		uwcc_hwmon_dev = NULL;
	}
}

/* --------------------------------------------------------------------------
 * ACPI INOU0000 discovery and lifecycle
 * -------------------------------------------------------------------------- */

static const struct acpi_device_id uwcc_acpi_ids[] = {
	{ UWCC_ACPI_HID, 0 },
	{ }
};
MODULE_DEVICE_TABLE(acpi, uwcc_acpi_ids);

static acpi_status uwcc_find_acpi_cb(acpi_handle handle, u32 level,
				     void *context, void **return_value)
{
	(void)level;
	(void)return_value;

	*(acpi_handle *)context = handle;
	return AE_CTRL_TERMINATE;
}

static acpi_status uwcc_find_mux_cb(acpi_handle handle, u32 level,
				    void *context, void **return_value)
{
	(void)level;
	(void)return_value;

	if (acpi_has_method(handle, "MXDS") && acpi_has_method(handle, "MXDM")) {
		*(acpi_handle *)context = handle;
		return AE_CTRL_TERMINATE;
	}
	return AE_OK;
}

static int uwcc_pm_notify(struct notifier_block *nb, unsigned long action, void *data)
{
	unsigned int i;

	(void)nb;
	(void)data;

	switch (action) {
	case PM_SUSPEND_PREPARE:
	case PM_HIBERNATION_PREPARE:
	case PM_RESTORE_PREPARE:
		/* Close admission immediately (C03) without blocking on ACPICA. */
		{
			struct pid *old_pid;

			spin_lock(&uwcc_deadman_lock);
			uwcc_deadman.suspending = true;
			old_pid = uwcc_deadman_clear_owner_locked();
			uwcc_deadman.armed = false;
			uwcc_deadman.tripped = true;
			if (!uwcc_deadman.restore_pending || uwcc_deadman.restore_only_if_idle) {
				uwcc_deadman.restore_pending = true;
				uwcc_deadman.restore_only_if_idle = false;
				uwcc_deadman.restore_epoch++;
				uwcc_deadman.backoff_step = 0;
			}
			spin_unlock(&uwcc_deadman_lock);
			put_pid(old_pid);
		}

		/*
		 * PM notifiers run on a blocking_notifier_call_chain (sleepable context)
		 * and no locks are held here, so cancel_delayed_work_sync() is safe and
		 * guarantees no in-flight timer callback races with the bounded restore.
		 */
		cancel_delayed_work_sync(&uwcc_deadman_work);
		/* Use a bounded budget on suspend/hibernation to minimize latched manual fan risk. */
		uwcc_deadman_trigger_restore_bounded(20, system_freezable_wq);
		break;
	case PM_POST_SUSPEND:
	case PM_POST_HIBERNATION:
	case PM_POST_RESTORE:
		/* Ensure any bounded restore worker finished before clearing cancel flag. */
		cancel_delayed_work_sync(&uwcc_deadman_work);
		/* Re-open CLAIM admission after resume while keeping tripped=true until explicit CLAIM. */
		spin_lock(&uwcc_deadman_lock);
		uwcc_deadman.suspending = false;
		uwcc_bounded_restore_cancel = false;
		if (uwcc_deadman.restore_pending && !uwcc_deadman.shutting_down)
			mod_delayed_work(UWCC_SYSTEM_WQ, &uwcc_deadman_work, 0);
		spin_unlock(&uwcc_deadman_lock);

		spin_lock(&uwcc_cache_lock);
		for (i = 0; i < UWCC_CACHE_COUNT; i++)
			uwcc_hwmon_cache[i].valid = false;
		spin_unlock(&uwcc_cache_lock);
		break;
	default:
		break;
	}

	return NOTIFY_DONE;
}

static struct notifier_block uwcc_pm_notifier = {
	.notifier_call = uwcc_pm_notify,
};

static int uwcc_reboot_notify(struct notifier_block *nb, unsigned long action, void *data)
{

	(void)nb;
	(void)data;

	switch (action) {
	case SYS_RESTART:
	case SYS_HALT:
	case SYS_POWER_OFF:
		/*
		 * Close CLAIM/HEARTBEAT admission via `rebooting = true` without setting
		 * `suspending = true` so deferred restore retries stay on `system_wq`
		 * (not `system_freezable_wq`) and are not suppressed during reboot.
		 */
		{
			struct pid *old_pid;

			spin_lock(&uwcc_deadman_lock);
			uwcc_deadman.rebooting = true;
			old_pid = uwcc_deadman_clear_owner_locked();
			uwcc_deadman.armed = false;
			uwcc_deadman.tripped = true;
			if (!uwcc_deadman.restore_pending || uwcc_deadman.restore_only_if_idle) {
				uwcc_deadman.restore_pending = true;
				uwcc_deadman.restore_only_if_idle = false;
				uwcc_deadman.restore_epoch++;
				uwcc_deadman.backoff_step = 0;
			}
			spin_unlock(&uwcc_deadman_lock);
			put_pid(old_pid);
		}

		/*
		 * Reboot notifiers run on a blocking_notifier_call_chain (sleepable context)
		 * and no locks are held here, so cancel_delayed_work_sync() is safe and
		 * guarantees no in-flight timer callback races with the bounded restore.
		 */
		cancel_delayed_work_sync(&uwcc_deadman_work);
		/* Use the same 200 ms (20-step) bounded budget as uwcc_pm_notify on reboot/poweroff to minimize latched manual fan risk. */
		uwcc_deadman_trigger_restore_bounded(20, UWCC_SYSTEM_WQ);

		if (action == SYS_RESTART && atomic_read(&uwcc_mux_cold_reboot_pending)) {
			/*
			 * Request a cold reboot via kernel reboot_mode without mutating
			 * ACPICA's global acpi_gbl_FADT.reset_value in place.
			 */
			reboot_mode = REBOOT_COLD;
			pr_info("uwcc_rs: forcing REBOOT_COLD for pending Display MUX boot mode transition\n");
		}
		break;
	default:
		break;
	}

	return NOTIFY_DONE;
}

static struct notifier_block uwcc_reboot_notifier = {
	.notifier_call = uwcc_reboot_notify,
};

int uwcc_acpi_init(struct uwcc_acpi_caps *out_caps)
{
	acpi_handle found = NULL;
	acpi_status status;
	u8 proj = 0, ver_hi = 0, ver_lo = 0;
	u32 flags = 0;
	int ret;

	if (!out_caps)
		return -EINVAL;

	memset(out_caps, 0, sizeof(*out_caps));
	atomic_set(&uwcc_fan_writers, 0);
	{
		spin_lock(&uwcc_deadman_lock);
		memset(&uwcc_deadman, 0, sizeof(uwcc_deadman));
		uwcc_bounded_restore_cancel = false;
		uwcc_bounded_restore_active = false;
		spin_unlock(&uwcc_deadman_lock);
	}

	status = acpi_get_devices(UWCC_ACPI_HID, uwcc_find_acpi_cb, &found, NULL);
	if (ACPI_FAILURE(status) || !found)
		return -ENODEV;

	mutex_lock(&uwcc_ec_lock);
	WRITE_ONCE(uwcc_project_id, 0);
	memset(uwcc_fan_rpm_seq, 0, sizeof(uwcc_fan_rpm_seq));
	spin_lock(&uwcc_cache_lock);
	memset(uwcc_hwmon_cache, 0, sizeof(uwcc_hwmon_cache));
	spin_unlock(&uwcc_cache_lock);
	uwcc_acpi_handle = found;
	uwcc_ecrr_handle = uwcc_resolve_method_handle(found, "ECRR");
	uwcc_ecrw_handle = uwcc_resolve_method_handle(found, "ECRW");
	uwcc_smrw_handle = uwcc_resolve_method_handle(found, "SMRW");
	uwcc_pwup_handle = uwcc_resolve_method_handle(found, "PWUP");
	uwcc_pwbt_handle = uwcc_resolve_method_handle(found, "PWBT");
	uwcc_pwdb_handle = uwcc_resolve_method_handle(found, "PWDB");

	if (!uwcc_ecrr_handle) {
		uwcc_acpi_handle = NULL;
		uwcc_ecrw_handle = NULL;
		uwcc_smrw_handle = NULL;
		uwcc_pwup_handle = NULL;
		uwcc_pwbt_handle = NULL;
		uwcc_pwdb_handle = NULL;
		mutex_unlock(&uwcc_ec_lock);
		return -ENODEV;
	}

	/* C03: advertise UWCC_FLAG_HAS_DEADMAN_TOKEN (not legacy UWCC_FLAG_HAS_DEADMAN) so stale clients fail closed. */
	flags |= UWCC_FLAG_HAS_EC | UWCC_FLAG_HAS_DEADMAN_TOKEN;
	if (uwcc_smrw_handle)
		flags |= UWCC_FLAG_HAS_SMRW;
	if (uwcc_pwup_handle)
		flags |= UWCC_FLAG_HAS_PWUP;
	if (uwcc_pwbt_handle)
		flags |= UWCC_FLAG_HAS_PWBT;
	if (uwcc_pwdb_handle)
		flags |= UWCC_FLAG_HAS_PWDB;
	if (uwcc_pwbt_handle || uwcc_pwdb_handle)
		flags |= UWCC_FLAG_GPU_POWER_EIGHTH_WATTS;

	if (uwcc_ec_read_locked(UWCC_EC_REG_PROJECT_ID, &proj) == 0) {
		out_caps->project_id = proj;
		WRITE_ONCE(uwcc_project_id, proj);
	}
	if (uwcc_ec_read_locked(UWCC_EC_REG_EC_VER_HI, &ver_hi) == 0 &&
	    uwcc_ec_read_locked(UWCC_EC_REG_EC_VER_LO, &ver_lo) == 0)
		out_caps->ec_version = ((u32)ver_hi << 8) | (u32)ver_lo;

	/* Discover NVIDIA DDS / Parade PS8461E MUX device (MXDS + MXDM) */
	uwcc_mux_handle = NULL;
	uwcc_mxds_handle = NULL;
	uwcc_mxdm_handle = NULL;
	uwcc_mux_backend = UWCC_MUX_BACKEND_NONE;
	uwcc_vend_handle = NULL;
	uwcc_dpmf_handle = NULL;
	uwcc_sdmf_handle = NULL;
	uwcc_blsc_handle = NULL;
	uwcc_tpnv_phys = 0;
	uwcc_tpnv_len = 0;
	atomic_set(&uwcc_mux_cold_reboot_pending, 0);
	uwcc_mux_staged_mode = UWCC_MUX_MODE_UNKNOWN;
	uwcc_mux_staged_uncertain = false;
	if (ACPI_SUCCESS(acpi_get_handle(NULL, "\\_SB.PC00.RP09.PXSX.LCD0", &uwcc_mux_handle))) {
		uwcc_mxds_handle = uwcc_resolve_method_handle(uwcc_mux_handle, "MXDS");
		uwcc_mxdm_handle = uwcc_resolve_method_handle(uwcc_mux_handle, "MXDM");
	}
	if (!uwcc_mxds_handle || !uwcc_mxdm_handle) {
		uwcc_mux_handle = NULL;
		uwcc_mxds_handle = NULL;
		uwcc_mxdm_handle = NULL;
		acpi_walk_namespace(ACPI_TYPE_DEVICE, ACPI_ROOT_OBJECT, 8,
				    uwcc_find_mux_cb, NULL, &uwcc_mux_handle, NULL);
		if (uwcc_mux_handle) {
			uwcc_mxds_handle = uwcc_resolve_method_handle(uwcc_mux_handle, "MXDS");
			uwcc_mxdm_handle = uwcc_resolve_method_handle(uwcc_mux_handle, "MXDM");
			if (!uwcc_mxds_handle || !uwcc_mxdm_handle) {
				uwcc_mux_handle = NULL;
				uwcc_mxds_handle = NULL;
				uwcc_mxdm_handle = NULL;
			}
		}
	}
	if (uwcc_mux_handle && uwcc_mxds_handle && uwcc_mxdm_handle) {
		uwcc_mux_backend = UWCC_MUX_BACKEND_ACPI_METHODS;
		flags |= UWCC_FLAG_HAS_MUX;
	} else {
#ifdef CONFIG_X86
		/*
		 * Fallback when AMI BIOS omits the NvDDSN20 SSDT (MXDS/MXDM) in dGPU-only:
		 * validate root DSDT TPNV (\TPNB, \TPNL, \VEND, \DPMF, \SDMF, \SSMP) before
		 * checking kernel lockdown so systems without TPNV do not log spurious audit denials.
		 */
		acpi_handle h_tpnb = NULL, h_tpnl = NULL, h_ssmp = NULL;
		acpi_handle h_vend = NULL, h_dpmf = NULL, h_sdmf = NULL, h_blsc = NULL;
		unsigned long long tpnb = 0, tpnl = 0, vend = 0, dpmf = 0, sdmf = 0;
		acpi_object_type ssmp_type = ACPI_TYPE_ANY;

		if (ACPI_SUCCESS(acpi_get_handle(NULL, "\\TPNB", &h_tpnb)) &&
		    ACPI_SUCCESS(acpi_get_handle(NULL, "\\TPNL", &h_tpnl)) &&
		    ACPI_SUCCESS(acpi_get_handle(NULL, "\\VEND", &h_vend)) &&
		    ACPI_SUCCESS(acpi_get_handle(NULL, "\\DPMF", &h_dpmf)) &&
		    ACPI_SUCCESS(acpi_get_handle(NULL, "\\SDMF", &h_sdmf)) &&
		    ACPI_SUCCESS(acpi_get_handle(NULL, "\\SSMP", &h_ssmp)) &&
		    ACPI_SUCCESS(acpi_get_type(h_ssmp, &ssmp_type)) &&
		    ssmp_type == ACPI_TYPE_LOCAL_REGION_FIELD &&
		    ACPI_SUCCESS(acpi_evaluate_integer(h_tpnb, NULL, NULL, &tpnb)) &&
		    ACPI_SUCCESS(acpi_evaluate_integer(h_tpnl, NULL, NULL, &tpnl)) &&
		    ACPI_SUCCESS(acpi_evaluate_integer(h_vend, NULL, NULL, &vend)) &&
		    ACPI_SUCCESS(acpi_evaluate_integer(h_dpmf, NULL, NULL, &dpmf)) &&
		    ACPI_SUCCESS(acpi_evaluate_integer(h_sdmf, NULL, NULL, &sdmf)) &&
		    tpnb != 0ULL && tpnl >= UWCC_TPNV_MIN_LEN && tpnl <= UWCC_TPNV_MAX_LEN &&
		    tpnb <= (u64)PHYS_ADDR_MAX && tpnb <= (u64)PHYS_ADDR_MAX - tpnl &&
		    dpmf >= UWCC_MUX_MODE_IGPU_ONLY && dpmf <= UWCC_MUX_MODE_DYNAMIC &&
		    sdmf <= 0xFFULL &&
		    region_intersects((resource_size_t)tpnb, (resource_size_t)tpnl,
				      IORESOURCE_SYSTEM_RAM,
				      IORES_DESC_NONE) == REGION_DISJOINT &&
		    !security_locked_down(LOCKDOWN_DEV_MEM) &&
		    !security_locked_down(LOCKDOWN_IOPORT)) {
			void __iomem *tpnv = acpi_os_map_iomem((phys_addr_t)tpnb, (size_t)tpnl);

			if (tpnv) {
				u16 mem_vend = (u16)readb(tpnv + UWCC_TPNV_OFF_VEND) |
					       ((u16)readb(tpnv + UWCC_TPNV_OFF_VEND + 1) << 8);
				u8 mem_dpmf = readb(tpnv + UWCC_TPNV_OFF_DPMF);
				u8 mem_sdmf = readb(tpnv + UWCC_TPNV_OFF_SDMF);

				acpi_os_unmap_iomem(tpnv, (size_t)tpnl);
				if (mem_vend == (u16)(vend & 0xFFFFU) &&
				    mem_dpmf == (u8)(dpmf & 0xFFU) &&
				    mem_sdmf == (u8)(sdmf & 0xFFU)) {
					(void)acpi_get_handle(NULL, "\\_SB.PC00.LPCB.EC0.BLSC", &h_blsc);
					uwcc_mux_backend = UWCC_MUX_BACKEND_DSDT_TPNV;
					uwcc_vend_handle = h_vend;
					uwcc_dpmf_handle = h_dpmf;
					uwcc_sdmf_handle = h_sdmf;
					uwcc_blsc_handle = h_blsc;
					uwcc_tpnv_phys = (phys_addr_t)tpnb;
					uwcc_tpnv_len = (size_t)tpnl;
					if (sdmf >= UWCC_MUX_MODE_IGPU_ONLY &&
					    sdmf <= UWCC_MUX_MODE_DYNAMIC &&
					    sdmf != dpmf) {
						uwcc_mux_staged_mode = (u32)sdmf;
						atomic_set(&uwcc_mux_cold_reboot_pending, 1);
					}
					flags |= UWCC_FLAG_HAS_MUX;
					pr_info("uwcc_rs: using DSDT TPNV fallback for Display MUX (dpmf=%llu, sdmf=%llu)\n",
						dpmf, sdmf);
				}
			}
		}
#endif
	}

	mutex_unlock(&uwcc_ec_lock);

#if IS_ENABLED(CONFIG_ACPI_WMI)
	atomic_set(&uwcc_wmi_bound, 0);
	if (wmi_has_guid(UWCC_WMI_EVENT_GUID)) {
		int wmi_ret = wmi_driver_register(&uwcc_wmi_driver);

		if (wmi_ret == 0) {
			uwcc_wmi_registered = true;
			if (atomic_read(&uwcc_wmi_bound) > 0)
				flags |= UWCC_FLAG_HAS_WMI_EVENTS;
		} else {
			pr_warn("uwcc_rs: wmi_driver_register failed (%d)\n", wmi_ret);
		}
	}
#endif

	ret = register_pm_notifier(&uwcc_pm_notifier);
	if (ret)
		goto err_unwind;
	uwcc_pm_notifier_registered = true;

	ret = register_reboot_notifier(&uwcc_reboot_notifier);
	if (ret)
		goto err_unwind_pm;
	uwcc_reboot_notifier_registered = true;

	out_caps->flags = flags;
	return 0;

err_unwind_pm:
	unregister_pm_notifier(&uwcc_pm_notifier);
	uwcc_pm_notifier_registered = false;
	spin_lock(&uwcc_deadman_lock);
	uwcc_deadman.shutting_down = true;
	uwcc_deadman.restore_pending = false;
	spin_unlock(&uwcc_deadman_lock);
	cancel_delayed_work_sync(&uwcc_deadman_work);
	cancel_work_sync(&uwcc_bounded_restore_work);
	spin_lock(&uwcc_deadman_lock);
	uwcc_bounded_restore_active = false;
	spin_unlock(&uwcc_deadman_lock);
err_unwind:
#if IS_ENABLED(CONFIG_ACPI_WMI)
	if (uwcc_wmi_registered) {
		wmi_driver_unregister(&uwcc_wmi_driver);
		uwcc_wmi_registered = false;
		atomic_set(&uwcc_wmi_bound, 0);
	}
#endif
	mutex_lock(&uwcc_ec_lock);
	WRITE_ONCE(uwcc_project_id, 0);
	memset(uwcc_fan_rpm_seq, 0, sizeof(uwcc_fan_rpm_seq));
	spin_lock(&uwcc_cache_lock);
	memset(uwcc_hwmon_cache, 0, sizeof(uwcc_hwmon_cache));
	spin_unlock(&uwcc_cache_lock);
	uwcc_acpi_handle = NULL;
	uwcc_ecrr_handle = NULL;
	uwcc_ecrw_handle = NULL;
	uwcc_smrw_handle = NULL;
	uwcc_pwup_handle = NULL;
	uwcc_pwbt_handle = NULL;
	uwcc_pwdb_handle = NULL;
	uwcc_mux_handle = NULL;
	uwcc_mxds_handle = NULL;
	uwcc_mxdm_handle = NULL;
	uwcc_mux_backend = UWCC_MUX_BACKEND_NONE;
	uwcc_vend_handle = NULL;
	uwcc_dpmf_handle = NULL;
	uwcc_sdmf_handle = NULL;
	uwcc_blsc_handle = NULL;
	uwcc_tpnv_phys = 0;
	uwcc_tpnv_len = 0;
	atomic_set(&uwcc_mux_cold_reboot_pending, 0);
	uwcc_mux_staged_mode = UWCC_MUX_MODE_UNKNOWN;
	uwcc_mux_staged_uncertain = false;
	mutex_unlock(&uwcc_ec_lock);
	return ret;
}

void uwcc_acpi_exit(void)
{
	int ret;

	if (uwcc_reboot_notifier_registered) {
		unregister_reboot_notifier(&uwcc_reboot_notifier);
		uwcc_reboot_notifier_registered = false;
	}
	if (uwcc_pm_notifier_registered) {
		unregister_pm_notifier(&uwcc_pm_notifier);
		uwcc_pm_notifier_registered = false;
	}

	uwcc_hwmon_unregister();

#if IS_ENABLED(CONFIG_ACPI_WMI)
	if (uwcc_wmi_registered) {
		wmi_driver_unregister(&uwcc_wmi_driver);
		uwcc_wmi_registered = false;
		atomic_set(&uwcc_wmi_bound, 0);
	}
#endif

	bool fan_restore_needed = false;

	{
		struct pid *old_pid;

		spin_lock(&uwcc_deadman_lock);
		fan_restore_needed = uwcc_deadman.owner_generation != 0ULL ||
				     uwcc_deadman.armed || uwcc_deadman.tripped ||
				     uwcc_deadman.restore_pending ||
				     uwcc_deadman.legacy_pwm_active;
		uwcc_deadman.shutting_down = true;
		old_pid = uwcc_deadman_clear_owner_locked();
		uwcc_deadman.armed = false;
		uwcc_deadman.tripped = true;
		uwcc_deadman.restore_pending = false;
		uwcc_deadman.restore_only_if_idle = false;
		uwcc_deadman.backoff_step = 0;
		spin_unlock(&uwcc_deadman_lock);
		put_pid(old_pid);
	}
	cancel_delayed_work_sync(&uwcc_deadman_work);
	cancel_work_sync(&uwcc_bounded_restore_work);
	spin_lock(&uwcc_deadman_lock);
	uwcc_bounded_restore_active = false;
	spin_unlock(&uwcc_deadman_lock);

	if (fan_restore_needed) {
		ret = uwcc_acpi_restore_fan_auto();
		if (ret && ret != -ENODEV)
			pr_warn("uwcc_rs: failed to restore auto fan control on exit (%d)\n", ret);
	}

	mutex_lock(&uwcc_ec_lock);
	WRITE_ONCE(uwcc_project_id, 0);
	memset(uwcc_fan_rpm_seq, 0, sizeof(uwcc_fan_rpm_seq));
	spin_lock(&uwcc_cache_lock);
	memset(uwcc_hwmon_cache, 0, sizeof(uwcc_hwmon_cache));
	spin_unlock(&uwcc_cache_lock);
	uwcc_acpi_handle = NULL;
	uwcc_ecrr_handle = NULL;
	uwcc_ecrw_handle = NULL;
	uwcc_smrw_handle = NULL;
	uwcc_pwup_handle = NULL;
	uwcc_pwbt_handle = NULL;
	uwcc_pwdb_handle = NULL;
	uwcc_mux_handle = NULL;
	uwcc_mxds_handle = NULL;
	uwcc_mxdm_handle = NULL;
	uwcc_mux_backend = UWCC_MUX_BACKEND_NONE;
	uwcc_vend_handle = NULL;
	uwcc_dpmf_handle = NULL;
	uwcc_sdmf_handle = NULL;
	uwcc_blsc_handle = NULL;
	uwcc_tpnv_phys = 0;
	uwcc_tpnv_len = 0;
	atomic_set(&uwcc_mux_cold_reboot_pending, 0);
	uwcc_mux_staged_mode = UWCC_MUX_MODE_UNKNOWN;
	uwcc_mux_staged_uncertain = false;
	mutex_unlock(&uwcc_ec_lock);

	atomic_set(&uwcc_fan_writers, 0);
	wake_up_interruptible_all(&uwcc_wmi_wq);
}

/* --------------------------------------------------------------------------
 * Thin kernel helpers for Rust core (IRQ-safe spinlock, time, waitqueue)
 * -------------------------------------------------------------------------- */

unsigned long uwcc_state_lock_irqsave(void)
{
	unsigned long flags;

	spin_lock_irqsave(&uwcc_state_lock, flags);
	return flags;
}

void uwcc_state_unlock_irqrestore(unsigned long flags)
{
	spin_unlock_irqrestore(&uwcc_state_lock, flags);
}

u64 uwcc_ktime_get_ns(void)
{
	return ktime_get_ns();
}

void uwcc_wmi_wake_all(void)
{
	wake_up_interruptible_all(&uwcc_wmi_wq);
}

/* Only Linux-facing entry points need the kernel's module ABI. */
static int __init uwcc_module_init(void)
{
	struct uwcc_info info;
	int ret = uwcc_rs_init();

	if (ret)
		return ret;
	if (!uwcc_rs_ioctl_get_info(&info)) {
		if (!(info.flags & UWCC_FLAG_HAS_HWMON))
			pr_warn("uwcc_rs: hwmon registration failed; continuing with /dev/uwcc only\n");
		pr_info("uwcc_rs: initialized /dev/uwcc (project_id=0x%02x, ec_ver=0x%04x, flags=0x%x)\n",
			info.project_id, info.ec_version, info.flags);
	}
	return 0;
}

static void __exit uwcc_module_exit(void)
{
	uwcc_rs_exit();
	pr_info("uwcc_rs: unloaded\n");
}

module_init(uwcc_module_init);
module_exit(uwcc_module_exit);
MODULE_LICENSE("GPL v2");
MODULE_AUTHOR("ucc-rusted contributors");
MODULE_DESCRIPTION("Uniwill INOU0000 EC/WMI/hwmon driver (no_std Rust)");
#ifdef UWCC_MODULE_VERSION
MODULE_VERSION(UWCC_MODULE_VERSION);
#else
MODULE_VERSION("1.3.0");
#endif
MODULE_INFO(uwcc_core, "rust-no-std");

#endif /* __KERNEL__ */
