/* SPDX-License-Identifier: GPL-3.0-or-later */
/*
 * Guest userspace test probe for Driver-in-VM (STAND.DRIVER / ADR-16).
 *
 * Exercises the real uwcc_rs.ko UAPI (/dev/uwcc) and hwmon sysfs inside a QEMU
 * Linux guest VM backed by clean-room virtual ACPI (INOU0000 / MUX0 / WMID).
 */

#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "uwcc.h"

struct test_result {
	const char *name;
	int passed;
	char detail[512];
};

#define MAX_TEST_RESULTS 16

static struct test_result results[MAX_TEST_RESULTS];
static int num_results = 0;
static int results_overflow = 0;

static void record_result(const char *name, int passed, const char *detail)
{
	struct test_result *r;
	if (num_results >= MAX_TEST_RESULTS) {
		results_overflow = 1;
		fprintf(stderr, "FATAL: guest_probe results[] capacity (%d) exceeded by %s\n",
			MAX_TEST_RESULTS, name ? name : "<null>");
		return;
	}
	r = &results[num_results++];
	r->name = name;
	r->passed = passed;
	snprintf(r->detail, sizeof(r->detail), "%s", detail ? detail : "");
}

static void msleep(unsigned int ms)
{
	struct timespec ts;
	ts.tv_sec = ms / 1000U;
	ts.tv_nsec = (long)(ms % 1000U) * 1000000L;
	while (nanosleep(&ts, &ts) == -1 && errno == EINTR)
		;
}

static int write_full(int fd, const void *buf, size_t len)
{
	const uint8_t *p = (const uint8_t *)buf;
	size_t rem = len;
	while (rem > 0) {
		ssize_t n = write(fd, p, rem);
		if (n < 0) {
			if (errno == EINTR)
				continue;
			return -errno;
		}
		if (n == 0)
			return -EIO;
		p += (size_t)n;
		rem -= (size_t)n;
	}
	return 0;
}

static int read_full(int fd, void *buf, size_t len)
{
	uint8_t *p = (uint8_t *)buf;
	size_t rem = len;
	while (rem > 0) {
		ssize_t n = read(fd, p, rem);
		if (n < 0) {
			if (errno == EINTR)
				continue;
			return -errno;
		}
		if (n == 0)
			return -EPIPE;
		p += (size_t)n;
		rem -= (size_t)n;
	}
	return 0;
}

static int waitpid_retry(pid_t pid, int *status)
{
	while (waitpid(pid, status, 0) < 0) {
		if (errno == EINTR)
			continue;
		return -errno;
	}
	return 0;
}

static int poll_retry(struct pollfd *pfd, nfds_t nfds, int timeout_ms)
{
	struct timespec start, now;
	int remaining = timeout_ms;
	if (timeout_ms > 0) {
		if (clock_gettime(CLOCK_MONOTONIC, &start) != 0)
			return -1;
	}
	for (;;) {
		int rc = poll(pfd, nfds, remaining);
		if (rc >= 0 || errno != EINTR)
			return rc;
		if (timeout_ms < 0)
			continue;
		if (timeout_ms == 0)
			continue;
		if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
			return -1;
		int64_t elapsed_ms = (int64_t)(now.tv_sec - start.tv_sec) * 1000LL +
				     (int64_t)(now.tv_nsec - start.tv_nsec) / 1000000LL;
		if (elapsed_ms < 0)
			elapsed_ms = 0;
		if (elapsed_ms >= (int64_t)timeout_ms)
			return 0;
		remaining = (int)((int64_t)timeout_ms - elapsed_ms);
	}
}

static ssize_t read_retry(int fd, void *buf, size_t len)
{
	ssize_t n;
	do {
		n = read(fd, buf, len);
	} while (n < 0 && errno == EINTR);
	return n;
}

static int read_sysfs_str(const char *path, char *buf, size_t len)
{
	int fd;
	ssize_t n;
	if (!buf || len == 0)
		return -EINVAL;
	fd = open(path, O_RDONLY);
	if (fd < 0)
		return -errno;
	n = read_retry(fd, buf, len - 1);
	if (n < 0) {
		int saved_errno = errno;
		close(fd);
		return -saved_errno;
	}
	close(fd);
	buf[n] = '\0';
	while (n > 0 && (buf[n - 1] == '\n' || buf[n - 1] == '\r')) {
		buf[n - 1] = '\0';
		n--;
	}
	return 0;
}

static int read_sysfs_long(const char *path, long *out)
{
	char buf[64];
	char *end = NULL;
	int rc = read_sysfs_str(path, buf, sizeof(buf));
	if (rc < 0)
		return rc;
	errno = 0;
	long val = strtol(buf, &end, 10);
	if (errno != 0 || end == buf || *end != '\0')
		return -EINVAL;
	*out = val;
	return 0;
}

static int ec_read_u8(int fd, uint16_t addr, uint8_t *val)
{
	struct uwcc_ec_reg reg;
	memset(&reg, 0, sizeof(reg));
	reg.addr = addr;
	if (ioctl(fd, UWCC_IOC_EC_READ, &reg) < 0)
		return -errno;
	*val = reg.val;
	return 0;
}

static int ec_write_u8(int fd, uint16_t addr, uint8_t val)
{
	struct uwcc_ec_reg reg;
	memset(&reg, 0, sizeof(reg));
	reg.addr = addr;
	reg.val = val;
	if (ioctl(fd, UWCC_IOC_EC_WRITE, &reg) < 0)
		return -errno;
	return 0;
}

static int deadman_claim_with_retry(int fd, uint64_t seq, uint32_t timeout_ms, uint64_t *tok_out)
{
	struct uwcc_heartbeat hb;
	int attempt;

	for (attempt = 0; attempt < 40; attempt++) {
		memset(&hb, 0, sizeof(hb));
		hb.seq = seq;
		hb.owner_generation = 0;
		hb.timeout_ms = timeout_ms;
		hb.flags = UWCC_HB_CLAIM;
		if (ioctl(fd, UWCC_IOC_HEARTBEAT, &hb) == 0) {
			*tok_out = hb.owner_generation;
			return 0;
		}
		if (errno != EAGAIN)
			return -errno;
		msleep(25);
	}
	return -EAGAIN;
}

static int deadman_beat(int fd, uint64_t seq, uint64_t tok, uint32_t timeout_ms)
{
	struct uwcc_heartbeat hb;
	memset(&hb, 0, sizeof(hb));
	hb.seq = seq;
	hb.owner_generation = tok;
	hb.timeout_ms = timeout_ms;
	hb.flags = 0;
	if (ioctl(fd, UWCC_IOC_HEARTBEAT, &hb) < 0)
		return -errno;
	return 0;
}

/* JSON outputs summary fields so we capture actual observed info too */
static struct uwcc_info observed_info;

static void test_probe_and_info(void)
{
	int fd = open(UWCC_DEVICE_PATH, O_RDWR);
	char detail[512];
	uint32_t expected_flags = UWCC_FLAG_HAS_EC |
				  UWCC_FLAG_HAS_SMRW |
				  UWCC_FLAG_HAS_PWUP |
				  UWCC_FLAG_HAS_WMI_EVENTS |
				  UWCC_FLAG_HAS_HWMON |
				  UWCC_FLAG_HAS_PWBT |
				  UWCC_FLAG_HAS_PWDB |
				  UWCC_FLAG_HAS_MUX |
				  UWCC_FLAG_GPU_POWER_EIGHTH_WATTS |
				  UWCC_FLAG_HAS_DEADMAN_TOKEN;

	if (fd < 0) {
		snprintf(detail, sizeof(detail), "open %s failed: errno=%d", UWCC_DEVICE_PATH, errno);
		record_result("probe_and_info", 0, detail);
		return;
	}

	memset(&observed_info, 0, sizeof(observed_info));
	if (ioctl(fd, UWCC_IOC_GET_INFO, &observed_info) < 0) {
		snprintf(detail, sizeof(detail), "UWCC_IOC_GET_INFO failed: errno=%d", errno);
		close(fd);
		record_result("probe_and_info", 0, detail);
		return;
	}
	close(fd);

	if (observed_info.api_version != UWCC_API_VERSION ||
	    observed_info.project_id != 0x1AU ||
	    observed_info.ec_version != 0x8600U ||
	    (observed_info.flags & expected_flags) != expected_flags ||
	    (observed_info.flags & UWCC_FLAG_HAS_DEADMAN) != 0U) {
		snprintf(detail, sizeof(detail),
			 "unexpected uwcc_info: api=%u proj=0x%x ec=0x%x flags=0x%x expected=0x%x",
			 observed_info.api_version, observed_info.project_id,
			 observed_info.ec_version, observed_info.flags, expected_flags);
		record_result("probe_and_info", 0, detail);
		return;
	}

	snprintf(detail, sizeof(detail),
		 "api=%u project_id=0x%x ec_version=0x%x flags=0x%x legacy_deadman=0",
		 observed_info.api_version, observed_info.project_id,
		 observed_info.ec_version, observed_info.flags);
	record_result("probe_and_info", 1, detail);
}

static void test_hwmon_telemetry(void)
{
	DIR *dir = opendir("/sys/class/hwmon");
	struct dirent *de;
	char base[512] = {0};
	char path[600];
	char str[64];
	long t1 = -1, t2 = -1, f1 = -1, f2 = -1, p1 = -1, p2 = -1;
	char detail[512];

	if (!dir) {
		record_result("hwmon_telemetry", 0, "opendir /sys/class/hwmon failed");
		return;
	}

	while ((de = readdir(dir)) != NULL) {
		if (de->d_name[0] == '.')
			continue;
		snprintf(path, sizeof(path), "/sys/class/hwmon/%s/name", de->d_name);
		if (read_sysfs_str(path, str, sizeof(str)) == 0 && strcmp(str, "uwcc") == 0) {
			snprintf(base, sizeof(base), "/sys/class/hwmon/%s", de->d_name);
			break;
		}
	}
	closedir(dir);

	if (base[0] == '\0') {
		record_result("hwmon_telemetry", 0, "no hwmon device with name == uwcc");
		return;
	}

	snprintf(path, sizeof(path), "%s/temp1_label", base);
	if (read_sysfs_str(path, str, sizeof(str)) < 0 || strcmp(str, "CPU (EC)") != 0) {
		record_result("hwmon_telemetry", 0, "temp1_label mismatch");
		return;
	}
	snprintf(path, sizeof(path), "%s/temp2_label", base);
	if (read_sysfs_str(path, str, sizeof(str)) < 0 || strcmp(str, "GPU (EC)") != 0) {
		record_result("hwmon_telemetry", 0, "temp2_label mismatch");
		return;
	}
	snprintf(path, sizeof(path), "%s/fan1_label", base);
	if (read_sysfs_str(path, str, sizeof(str)) < 0 || strcmp(str, "CPU Fan") != 0) {
		record_result("hwmon_telemetry", 0, "fan1_label mismatch");
		return;
	}
	snprintf(path, sizeof(path), "%s/fan2_label", base);
	if (read_sysfs_str(path, str, sizeof(str)) < 0 || strcmp(str, "GPU Fan") != 0) {
		record_result("hwmon_telemetry", 0, "fan2_label mismatch");
		return;
	}

	snprintf(path, sizeof(path), "%s/temp1_input", base);
	if (read_sysfs_long(path, &t1) != 0) {
		record_result("hwmon_telemetry", 0, "temp1_input read failed");
		return;
	}
	snprintf(path, sizeof(path), "%s/temp2_input", base);
	if (read_sysfs_long(path, &t2) != 0) {
		record_result("hwmon_telemetry", 0, "temp2_input read failed");
		return;
	}
	snprintf(path, sizeof(path), "%s/fan1_input", base);
	if (read_sysfs_long(path, &f1) != 0) {
		record_result("hwmon_telemetry", 0, "fan1_input read failed");
		return;
	}
	snprintf(path, sizeof(path), "%s/fan2_input", base);
	if (read_sysfs_long(path, &f2) != 0) {
		record_result("hwmon_telemetry", 0, "fan2_input read failed");
		return;
	}
	snprintf(path, sizeof(path), "%s/pwm1", base);
	if (read_sysfs_long(path, &p1) != 0) {
		record_result("hwmon_telemetry", 0, "pwm1 read failed");
		return;
	}
	snprintf(path, sizeof(path), "%s/pwm2", base);
	if (read_sysfs_long(path, &p2) != 0) {
		record_result("hwmon_telemetry", 0, "pwm2 read failed");
		return;
	}

	if (t1 != 52000 || t2 != 46000 || f1 != 3000 || f2 != 2800 || p1 != 128 || p2 != 102) {
		snprintf(detail, sizeof(detail),
			 "values mismatch: t1=%ld t2=%ld f1=%ld f2=%ld p1=%ld p2=%ld",
			 t1, t2, f1, f2, p1, p2);
		record_result("hwmon_telemetry", 0, detail);
		return;
	}

	snprintf(detail, sizeof(detail),
		 "t1=%ld t2=%ld f1=%ld f2=%ld p1=%ld p2=%ld", t1, t2, f1, f2, p1, p2);
	record_result("hwmon_telemetry", 1, detail);
}

static void test_ioctl_ec_smrw_pwup_wmi_gpu_mux(void)
{
	int rw_fd = open(UWCC_DEVICE_PATH, O_RDWR);
	int ro_fd = open(UWCC_DEVICE_PATH, O_RDONLY | O_NONBLOCK);
	char detail[512];
	uint8_t val = 0;
	struct uwcc_ec_reg reg;
	struct uwcc_smrw smrw;
	struct uwcc_pwup pwup = {0};
	struct uwcc_gpu_power gp = {0};
	struct uwcc_mux_state mux;
	struct uwcc_wmi_event ev1 = {0}, ev2 = {0};
	struct pollfd pfd;
	const uint8_t expected_smrw[12] = {
		0x2D, 0x41, 0x5A, 0x1E, 0x19, 0x14,
		0x01, 0x37, 0x00, 0x55, 0xAA, 0x12
	};

	if (rw_fd < 0 || ro_fd < 0) {
		snprintf(detail, sizeof(detail), "open failed: rw=%d ro=%d", rw_fd, ro_fd);
		if (rw_fd >= 0) close(rw_fd);
		if (ro_fd >= 0) close(ro_fd);
		record_result("ioctl_ec_smrw_pwup_wmi_gpu_mux", 0, detail);
		return;
	}

	/* EC_READ positive & negative */
	if (ec_read_u8(rw_fd, 0x0740, &val) != 0 || val != 0x1AU) {
		snprintf(detail, sizeof(detail), "EC_READ 0x0740 expected 0x1A got 0x%x", val);
		goto fail;
	}
	if (ec_read_u8(rw_fd, 0x043E, &val) != 0 || val != 52U) {
		snprintf(detail, sizeof(detail), "EC_READ 0x043E expected 52 got %u", val);
		goto fail;
	}
	memset(&reg, 0, sizeof(reg));
	reg.addr = 0x0300;
	if (ioctl(rw_fd, UWCC_IOC_EC_READ, &reg) == 0 || errno != ERANGE) {
		snprintf(detail, sizeof(detail), "EC_READ 0x0300 negative guard failed errno=%d", errno);
		goto fail;
	}
	memset(&reg, 0, sizeof(reg));
	reg.addr = 0x0740;
	reg._pad = 1;
	if (ioctl(rw_fd, UWCC_IOC_EC_READ, &reg) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "EC_READ pad=1 negative guard failed errno=%d", errno);
		goto fail;
	}

	/* EC_WRITE negative permission / RO guards */
	if (ec_write_u8(ro_fd, 0x0751, 0x00) != -EPERM) {
		snprintf(detail, sizeof(detail), "EC_WRITE on O_RDONLY expected -EPERM");
		goto fail;
	}
	if (ec_write_u8(rw_fd, 0x043E, 0x00) != -EACCES) {
		snprintf(detail, sizeof(detail), "EC_WRITE RO reg expected -EACCES");
		goto fail;
	}

	/* SMRW positive & negative */
	memset(&smrw, 0, sizeof(smrw));
	smrw.offset = 0;
	smrw.len = 12;
	if (ioctl(rw_fd, UWCC_IOC_SMRW, &smrw) < 0 ||
	    memcmp(smrw.data, expected_smrw, sizeof(expected_smrw)) != 0) {
		snprintf(detail, sizeof(detail), "SMRW read mismatch");
		goto fail;
	}
	memset(&smrw, 0, sizeof(smrw));
	smrw.len = 0;
	if (ioctl(rw_fd, UWCC_IOC_SMRW, &smrw) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "SMRW len=0 guard failed");
		goto fail;
	}
	memset(&smrw, 0, sizeof(smrw));
	smrw.len = 65;
	if (ioctl(rw_fd, UWCC_IOC_SMRW, &smrw) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "SMRW len=65 guard failed");
		goto fail;
	}
	memset(&smrw, 0, sizeof(smrw));
	smrw.offset = 0x00F0;
	smrw.len = 32;
	if (ioctl(rw_fd, UWCC_IOC_SMRW, &smrw) == 0 || errno != ERANGE) {
		snprintf(detail, sizeof(detail), "SMRW range guard failed");
		goto fail;
	}

	/* Nonblocking WMI ring initially empty */
	pfd.fd = ro_fd;
	pfd.events = POLLIN;
	pfd.revents = 0;
	if (poll_retry(&pfd, 1, 0) != 0) {
		snprintf(detail, sizeof(detail), "initial WMI poll not empty");
		goto fail;
	}
	if (read_retry(ro_fd, &ev1, sizeof(ev1)) >= 0 || errno != EAGAIN) {
		snprintf(detail, sizeof(detail), "initial nonblocking WMI read expected EAGAIN");
		goto fail;
	}

	/* PWUP negative guards */
	pwup.enable = 1;
	pwup.level = 0;
	if (ioctl(rw_fd, UWCC_IOC_PWUP, &pwup) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "PWUP (1,0) guard failed");
		goto fail;
	}
	pwup.enable = 0;
	pwup.level = 1;
	if (ioctl(rw_fd, UWCC_IOC_PWUP, &pwup) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "PWUP (0,1) guard failed");
		goto fail;
	}
	pwup.enable = 1;
	pwup.level = 8;
	if (ioctl(rw_fd, UWCC_IOC_PWUP, &pwup) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "PWUP (1,8) guard failed");
		goto fail;
	}

	/* PWUP positive level 3 -> WMI code 0xC3 */
	pwup.enable = 1;
	pwup.level = 3;
	if (ioctl(rw_fd, UWCC_IOC_PWUP, &pwup) < 0) {
		snprintf(detail, sizeof(detail), "PWUP (1,3) failed errno=%d", errno);
		goto fail;
	}
	if (ec_read_u8(rw_fd, 0x0431, &val) != 0 || val != 3U) {
		snprintf(detail, sizeof(detail), "PWUP mirror 0x0431 mismatch val=%u", val);
		goto fail;
	}
	pfd.revents = 0;
	if (poll_retry(&pfd, 1, 2000) <= 0 || (pfd.revents & POLLIN) == 0) {
		snprintf(detail, sizeof(detail), "WMI poll after PWUP(1,3) timed out");
		goto fail;
	}
	if (read_retry(ro_fd, &ev1, sizeof(ev1)) != (ssize_t)sizeof(ev1) ||
	    ev1.code != 0xC3U || ev1.timestamp_ns == 0) {
		snprintf(detail, sizeof(detail), "WMI event 1 mismatch code=0x%x ts=%llu",
			 ev1.code, (unsigned long long)ev1.timestamp_ns);
		goto fail;
	}

	/* PWUP positive disable -> WMI code 0xC0 */
	pwup.enable = 0;
	pwup.level = 0;
	if (ioctl(rw_fd, UWCC_IOC_PWUP, &pwup) < 0) {
		snprintf(detail, sizeof(detail), "PWUP (0,0) failed errno=%d", errno);
		goto fail;
	}
	if (ec_read_u8(rw_fd, 0x0431, &val) != 0 || val != 0U) {
		snprintf(detail, sizeof(detail), "PWUP disable mirror mismatch val=%u", val);
		goto fail;
	}
	pfd.revents = 0;
	if (poll_retry(&pfd, 1, 2000) <= 0 || (pfd.revents & POLLIN) == 0) {
		snprintf(detail, sizeof(detail), "WMI poll after PWUP(0,0) timed out");
		goto fail;
	}
	if (read_retry(ro_fd, &ev2, sizeof(ev2)) != (ssize_t)sizeof(ev2) ||
	    ev2.code != 0xC0U || ev2.timestamp_ns < ev1.timestamp_ns) {
		snprintf(detail, sizeof(detail), "WMI event 2 mismatch code=0x%x", ev2.code);
		goto fail;
	}

	/* GPU_POWER positive & negative */
	gp.op = UWCC_GPU_POWER_OP_BASE_TGP;
	gp.value = 920U; /* 115 W in 1/8 W */
	if (ioctl(rw_fd, UWCC_IOC_GPU_POWER, &gp) < 0) {
		snprintf(detail, sizeof(detail), "GPU_POWER BASE_TGP failed errno=%d", errno);
		goto fail;
	}
	gp.op = UWCC_GPU_POWER_OP_DYNAMIC_BOOST;
	gp.value = 200U; /* 25 W in 1/8 W */
	if (ioctl(rw_fd, UWCC_IOC_GPU_POWER, &gp) < 0) {
		snprintf(detail, sizeof(detail), "GPU_POWER DB failed errno=%d", errno);
		goto fail;
	}
	gp.op = UWCC_GPU_POWER_OP_BASE_TGP;
	gp.value = UWCC_PWBT_MAX_WATTS + 1U;
	if (ioctl(rw_fd, UWCC_IOC_GPU_POWER, &gp) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "GPU_POWER BASE_TGP overflow guard failed");
		goto fail;
	}
	gp.op = UWCC_GPU_POWER_OP_DYNAMIC_BOOST;
	gp.value = UWCC_PWDB_MAX_WATTS + 1U;
	if (ioctl(rw_fd, UWCC_IOC_GPU_POWER, &gp) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "GPU_POWER DB overflow guard failed");
		goto fail;
	}
	gp.op = 99U;
	gp.value = 0U;
	if (ioctl(rw_fd, UWCC_IOC_GPU_POWER, &gp) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "GPU_POWER op guard failed");
		goto fail;
	}

	/* MUX_GET / MUX_SET positive & negative */
	memset(&mux, 0, sizeof(mux));
	if (ioctl(rw_fd, UWCC_IOC_MUX_GET, &mux) < 0 ||
	    mux.active_gpu != UWCC_MUX_ACTIVE_IGPU ||
	    mux.boot_mode != UWCC_MUX_MODE_MSHYBRID) {
		snprintf(detail, sizeof(detail), "initial MUX_GET mismatch active=%u mode=%u",
			 mux.active_gpu, mux.boot_mode);
		goto fail;
	}
	mux.active_gpu = UWCC_MUX_ACTIVE_DGPU;
	mux.boot_mode = UWCC_MUX_MODE_DGPU_ONLY;
	if (ioctl(rw_fd, UWCC_IOC_MUX_SET, &mux) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "MUX_SET live switch guard failed");
		goto fail;
	}
	mux.active_gpu = 0;
	mux.boot_mode = 5;
	if (ioctl(rw_fd, UWCC_IOC_MUX_SET, &mux) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "MUX_SET out-of-range mode guard failed");
		goto fail;
	}
	mux.active_gpu = 0;
	mux.boot_mode = UWCC_MUX_MODE_DGPU_ONLY;
	if (ioctl(rw_fd, UWCC_IOC_MUX_SET, &mux) < 0) {
		snprintf(detail, sizeof(detail), "MUX_SET failed errno=%d", errno);
		goto fail;
	}
	memset(&mux, 0, sizeof(mux));
	if (ioctl(rw_fd, UWCC_IOC_MUX_GET, &mux) < 0 || mux.boot_mode != UWCC_MUX_MODE_DGPU_ONLY) {
		snprintf(detail, sizeof(detail), "post-set MUX_GET mismatch mode=%u", mux.boot_mode);
		goto fail;
	}

	close(rw_fd);
	close(ro_fd);
	record_result("ioctl_ec_smrw_pwup_wmi_gpu_mux", 1,
		      "ec_read,smrw,pwup,wmi(0xC3,0xC0),gpu_power(920,200),mux(3->2)");
	return;

fail:
	close(rw_fd);
	close(ro_fd);
	record_result("ioctl_ec_smrw_pwup_wmi_gpu_mux", 0, detail);
}

static void test_deadman_c03_timeout(void)
{
	int fd1 = open(UWCC_DEVICE_PATH, O_RDWR);
	int fd2 = open(UWCC_DEVICE_PATH, O_RDWR);
	char detail[512];
	uint64_t tok1 = 0, tok2 = 0;
	uint8_t v_c6 = 0, v_51 = 0, v_duty = 0;
	struct uwcc_heartbeat hb;

	if (fd1 < 0 || fd2 < 0) {
		snprintf(detail, sizeof(detail), "open failed fd1=%d fd2=%d", fd1, fd2);
		if (fd1 >= 0) close(fd1);
		if (fd2 >= 0) close(fd2);
		record_result("deadman_c03_timeout", 0, detail);
		return;
	}

	/* Unclaimed manual fan write must fail (-EPIPE); safe auto-fan write succeeds */
	if (ec_write_u8(fd1, 0x0751, 0x40) != -EPIPE ||
	    ec_write_u8(fd1, 0x0787, 0x01) != -EPIPE ||
	    ec_write_u8(fd1, 0x07C6, 0x04) != -EPIPE ||
	    ec_write_u8(fd1, 0x1804, 120) != -EPIPE) {
		snprintf(detail, sizeof(detail), "unclaimed manual fan write not rejected with -EPIPE");
		goto fail;
	}
	if (ec_write_u8(fd1, 0x0751, 0x00) != 0) {
		snprintf(detail, sizeof(detail), "unclaimed safe auto write failed");
		goto fail;
	}

	/* C03 CLAIM validation */
	memset(&hb, 0, sizeof(hb));
	hb.seq = 1;
	hb.owner_generation = 1; /* forbidden non-zero */
	hb.timeout_ms = 5000;
	hb.flags = UWCC_HB_CLAIM;
	if (ioctl(fd1, UWCC_IOC_HEARTBEAT, &hb) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "CLAIM owner_generation!=0 not rejected");
		goto fail;
	}
	hb.owner_generation = 0;
	hb.timeout_ms = 4999;
	if (ioctl(fd1, UWCC_IOC_HEARTBEAT, &hb) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "CLAIM timeout < 5000 not rejected");
		goto fail;
	}
	hb.timeout_ms = 30001;
	if (ioctl(fd1, UWCC_IOC_HEARTBEAT, &hb) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "CLAIM timeout > 30000 not rejected");
		goto fail;
	}
	hb.timeout_ms = 5000;
	hb.flags = 0x02U;
	if (ioctl(fd1, UWCC_IOC_HEARTBEAT, &hb) == 0 || errno != EINVAL) {
		snprintf(detail, sizeof(detail), "CLAIM unknown flags not rejected");
		goto fail;
	}

	/* Valid CLAIM on fd1 */
	if (deadman_claim_with_retry(fd1, 1, 5000, &tok1) != 0 || tok1 == 0ULL) {
		snprintf(detail, sizeof(detail), "valid CLAIM failed tok1=%llu", (unsigned long long)tok1);
		goto fail;
	}

	/* Concurrent CLAIM & foreign owner rejection */
	memset(&hb, 0, sizeof(hb));
	hb.seq = 1;
	hb.owner_generation = 0;
	hb.timeout_ms = 5000;
	hb.flags = UWCC_HB_CLAIM;
	if (ioctl(fd1, UWCC_IOC_HEARTBEAT, &hb) == 0 || errno != EBUSY) {
		snprintf(detail, sizeof(detail), "duplicate CLAIM on same fd not -EBUSY");
		goto fail;
	}
	if (ioctl(fd2, UWCC_IOC_HEARTBEAT, &hb) == 0 || errno != EBUSY) {
		snprintf(detail, sizeof(detail), "concurrent CLAIM on fd2 not -EBUSY");
		goto fail;
	}
	if (ec_write_u8(fd2, 0x1804, 100) != -EBUSY) {
		snprintf(detail, sizeof(detail), "fd2 manual fan write not -EBUSY");
		goto fail;
	}
	if (deadman_beat(fd2, 2, tok1, 5000) != -ESTALE) {
		snprintf(detail, sizeof(detail), "fd2 HEARTBEAT with fd1 token not -ESTALE");
		goto fail;
	}

	/* Stale seq / wrong token rejections on fd1 */
	if (deadman_beat(fd1, 1, tok1, 5000) != -EINVAL) {
		snprintf(detail, sizeof(detail), "non-increasing seq not -EINVAL");
		goto fail;
	}
	if (deadman_beat(fd1, 2, tok1 + 1ULL, 5000) != -ESTALE) {
		snprintf(detail, sizeof(detail), "wrong token not -ESTALE");
		goto fail;
	}

	/* Valid renewal + manual fan writes */
	if (deadman_beat(fd1, 2, tok1, 5000) != 0) {
		snprintf(detail, sizeof(detail), "valid HEARTBEAT seq=2 failed");
		goto fail;
	}
	if (ec_write_u8(fd1, 0x07C6, 0x04) != 0 ||
	    ec_write_u8(fd1, 0x0751, 0x40) != 0 ||
	    ec_write_u8(fd1, 0x1804, 150) != 0) {
		snprintf(detail, sizeof(detail), "claimed manual fan write failed");
		goto fail;
	}
	if (ec_write_u8(fd1, 0x1804, 201) != -EINVAL) {
		snprintf(detail, sizeof(detail), "duty > 200 not -EINVAL");
		goto fail;
	}
	if (ec_read_u8(fd1, 0x07C6, &v_c6) != 0 || (v_c6 & 0x04U) != 0x04U ||
	    ec_read_u8(fd1, 0x0751, &v_51) != 0 || (v_51 & 0xC0U) != 0x40U ||
	    ec_read_u8(fd1, 0x1804, &v_duty) != 0 || v_duty != 150U) {
		snprintf(detail, sizeof(detail), "manual fan readback mismatch c6=0x%x 51=0x%x d=%u",
			 v_c6, v_51, v_duty);
		goto fail;
	}

	/* Sleep past 5000 ms deadline without heartbeats -> kernel timer trips & auto-restores */
	msleep(5800);

	if (ec_read_u8(fd1, 0x07C6, &v_c6) != 0 || (v_c6 & 0x07U) != 0U ||
	    ec_read_u8(fd1, 0x0751, &v_51) != 0 || (v_51 & 0x40U) != 0U) {
		snprintf(detail, sizeof(detail), "timeout did not restore auto fan c6=0x%x 51=0x%x",
			 v_c6, v_51);
		goto fail;
	}
	if (deadman_beat(fd1, 3, tok1, 5000) != -ESTALE ||
	    ec_write_u8(fd1, 0x1804, 120) != -ESTALE) {
		snprintf(detail, sizeof(detail), "tripped latch did not reject stale beat/write");
		goto fail;
	}

	/* Explicit re-CLAIM clears tripped latch and issues higher monotonic token */
	if (deadman_claim_with_retry(fd1, 1, 5000, &tok2) != 0 || tok2 <= tok1) {
		snprintf(detail, sizeof(detail), "re-CLAIM after trip failed tok1=%llu tok2=%llu",
			 (unsigned long long)tok1, (unsigned long long)tok2);
		goto fail;
	}

	close(fd2);
	close(fd1);
	snprintf(detail, sizeof(detail), "tok1=%llu tok2=%llu timeout_auto_restored=1",
		 (unsigned long long)tok1, (unsigned long long)tok2);
	record_result("deadman_c03_timeout", 1, detail);
	return;

fail:
	close(fd2);
	close(fd1);
	record_result("deadman_c03_timeout", 0, detail);
}

static void test_deadman_sigkill_restore(void)
{
	int pfd[2];
	pid_t pid;
	int status = 0;
	uint64_t tok3 = 0;
	uint8_t v_c6 = 0, v_51 = 0;
	int obs_fd;
	char detail[512];

	/* Allow close(fd1) release restore from previous test to settle */
	msleep(200);

	if (pipe(pfd) < 0) {
		record_result("deadman_sigkill_restore", 0, "pipe failed");
		return;
	}

	pid = fork();
	if (pid < 0) {
		close(pfd[0]);
		close(pfd[1]);
		record_result("deadman_sigkill_restore", 0, "fork failed");
		return;
	}

	if (pid == 0) {
		int cfd;
		uint64_t ctok = 0;

		close(pfd[0]);
		cfd = open(UWCC_DEVICE_PATH, O_RDWR);
		if (cfd < 0)
			_exit(10);
		if (deadman_claim_with_retry(cfd, 1, 15000, &ctok) != 0)
			_exit(11);
		/* Phase 2 verifies clean RamFan 1.5 (project_id=0x1A) SIGKILL restore:
		 * do not write legacy PWM 0x1804/0x1809 here (Phase 1 already tests legacy PWM),
		 * so uwcc_deadman.legacy_pwm_active stays false and F-14 preserves 0x0751 BIT(7).
		 */
		if (ec_write_u8(cfd, 0x07C6, 0x04) != 0 ||
		    ec_write_u8(cfd, 0x0751, 0xC0) != 0)
			_exit(12);
		if (write_full(pfd[1], &ctok, sizeof(ctok)) != 0)
			_exit(13);
		for (;;)
			pause();
	}

	close(pfd[1]);
	if (read_full(pfd[0], &tok3, sizeof(tok3)) != 0) {
		kill(pid, SIGKILL);
		waitpid_retry(pid, &status);
		close(pfd[0]);
		record_result("deadman_sigkill_restore", 0, "child setup failed before CLAIM");
		return;
	}
	close(pfd[0]);

	obs_fd = open(UWCC_DEVICE_PATH, O_RDWR);
	if (obs_fd < 0) {
		kill(pid, SIGKILL);
		waitpid_retry(pid, &status);
		record_result("deadman_sigkill_restore", 0, "parent open failed");
		return;
	}
	if (ec_read_u8(obs_fd, 0x07C6, &v_c6) != 0 || (v_c6 & 0x04U) != 0x04U ||
	    ec_read_u8(obs_fd, 0x0751, &v_51) != 0 || (v_51 & 0xC0U) != 0xC0U) {
		kill(pid, SIGKILL);
		waitpid_retry(pid, &status);
		close(obs_fd);
		snprintf(detail, sizeof(detail), "child manual fan bits not active before SIGKILL c6=0x%x 51=0x%x",
			 v_c6, v_51);
		record_result("deadman_sigkill_restore", 0, detail);
		return;
	}

	kill(pid, SIGKILL);
	if (waitpid_retry(pid, &status) != 0 || !WIFSIGNALED(status) || WTERMSIG(status) != SIGKILL) {
		close(obs_fd);
		record_result("deadman_sigkill_restore", 0, "waitpid failed or child not killed by SIGKILL");
		return;
	}
	msleep(250);

	if (ec_read_u8(obs_fd, 0x07C6, &v_c6) != 0 || (v_c6 & 0x07U) != 0U ||
	    ec_read_u8(obs_fd, 0x0751, &v_51) != 0 || (v_51 & 0x40U) != 0U ||
	    (v_51 & 0x80U) != 0x80U) {
		close(obs_fd);
		snprintf(detail, sizeof(detail),
			 "SIGKILL restore mismatch (expected c6&7==0, 51&0x40==0, 51&0x80==0x80) c6=0x%x 51=0x%x",
			 v_c6, v_51);
		record_result("deadman_sigkill_restore", 0, detail);
		return;
	}

	close(obs_fd);
	snprintf(detail, sizeof(detail), "tok3=%llu sigkill_auto_restored=1", (unsigned long long)tok3);
	record_result("deadman_sigkill_restore", 1, detail);
}

static int trigger_acpi_s3_suspend(void)
{
	char mem_sleep[128] = {0};
	char states[128] = {0};
	int fd;

	read_sysfs_str("/sys/power/state", states, sizeof(states));
	read_sysfs_str("/sys/power/mem_sleep", mem_sleep, sizeof(mem_sleep));

	fd = open("/sys/power/mem_sleep", O_WRONLY);
	if (fd >= 0) {
		if (write(fd, "deep", 4) < 0) {
			/* best-effort select deep S3 if supported */
		}
		close(fd);
	}
	read_sysfs_str("/sys/power/mem_sleep", mem_sleep, sizeof(mem_sleep));
	fprintf(stderr, "guest_probe: s3 states=[%s] mem_sleep=[%s]\n", states, mem_sleep);

	fflush(stdout);
	fflush(stderr);

	fd = open("/sys/power/state", O_WRONLY);
	if (fd < 0)
		return -errno;
	{
		int wrc = write_full(fd, "mem", 3);
		if (wrc < 0) {
			close(fd);
			return wrc;
		}
	}
	close(fd);
	return 0;
}

static void test_pm_suspend_resume_restore(void)
{
	int fd = open(UWCC_DEVICE_PATH, O_RDWR);
	uint64_t tok4 = 0, tok5 = 0;
	uint8_t v_c6 = 0, v_51 = 0;
	int rc;
	char detail[512];

	if (fd < 0) {
		record_result("pm_suspend_resume_restore", 0, "open failed");
		return;
	}

	if (deadman_claim_with_retry(fd, 1, 20000, &tok4) != 0) {
		close(fd);
		record_result("pm_suspend_resume_restore", 0, "CLAIM before suspend failed");
		return;
	}
	if (ec_write_u8(fd, 0x07C6, 0x04) != 0 ||
	    ec_write_u8(fd, 0x0751, 0x40) != 0) {
		close(fd);
		record_result("pm_suspend_resume_restore", 0, "manual fan write before suspend failed");
		return;
	}

	rc = trigger_acpi_s3_suspend();
	if (rc < 0) {
		close(fd);
		snprintf(detail, sizeof(detail), "PM suspend failed rc=%d", rc);
		record_result("pm_suspend_resume_restore", 0, detail);
		return;
	}

	/* Allow PM_POST_SUSPEND / bounded restore state to stabilize cleanly */
	msleep(100);

	if (ec_read_u8(fd, 0x07C6, &v_c6) != 0 || (v_c6 & 0x07U) != 0U ||
	    ec_read_u8(fd, 0x0751, &v_51) != 0 || (v_51 & 0x40U) != 0U) {
		close(fd);
		snprintf(detail, sizeof(detail), "PM_SUSPEND_PREPARE did not restore auto fan c6=0x%x 51=0x%x",
			 v_c6, v_51);
		record_result("pm_suspend_resume_restore", 0, detail);
		return;
	}
	if (deadman_beat(fd, 2, tok4, 10000) != -ESTALE ||
	    ec_write_u8(fd, 0x1804, 100) != -ESTALE) {
		close(fd);
		record_result("pm_suspend_resume_restore", 0, "old deadman token survived suspend");
		return;
	}
	if (deadman_claim_with_retry(fd, 1, 5000, &tok5) != 0 || tok5 <= tok4) {
		close(fd);
		snprintf(detail, sizeof(detail), "re-CLAIM after PM_POST_SUSPEND failed tok4=%llu tok5=%llu",
			 (unsigned long long)tok4, (unsigned long long)tok5);
		record_result("pm_suspend_resume_restore", 0, detail);
		return;
	}

	close(fd);
	snprintf(detail, sizeof(detail), "tok4=%llu tok5=%llu acpi_s3_wake_restored=1",
		 (unsigned long long)tok4, (unsigned long long)tok5);
	record_result("pm_suspend_resume_restore", 1, detail);
}

static void test_f14_non_boost_and_tcc_no_deadman(void)
{
	int fd, obs_fd;
	int rc_boost, rc_sw;
	uint8_t v_51 = 0, v_86 = 0;
	char detail[512];

	/* Allow release-restore from previous test to settle cleanly. */
	msleep(250);

	fd = open(UWCC_DEVICE_PATH, O_RDWR);
	if (fd < 0) {
		record_result("f14_non_boost_and_tcc_no_deadman", 0, "open failed");
		return;
	}

	/*
	 * F-14 regression: writing non-boost 0x0751 ((val & 0x40) == 0) and
	 * 0x0786 (TCC_OFFSET_C) without a manual-fan dead-man lease must succeed.
	 */
	if (ec_write_u8(fd, 0x0751, 0x80) != 0) {
		snprintf(detail, sizeof(detail), "non-boost 0x0751=0x80 rejected without deadman");
		goto fail;
	}
	if (ec_write_u8(fd, 0x0786, 0x0A) != 0) {
		snprintf(detail, sizeof(detail), "TCC 0x0786=0x0A rejected without deadman");
		goto fail;
	}

	/* Manual-fan writes (0x0751 BIT(6) boost, 0x0787) must still be gated. */
	rc_boost = ec_write_u8(fd, 0x0751, 0x40);
	rc_sw = ec_write_u8(fd, 0x0787, 0x01);
	if ((rc_boost != -ESTALE && rc_boost != -EPIPE) ||
	    (rc_sw != -ESTALE && rc_sw != -EPIPE)) {
		snprintf(detail, sizeof(detail),
			 "manual fan writes not gated without deadman boost=%d sw=%d",
			 rc_boost, rc_sw);
		goto fail;
	}

	/* Sleep >15s (past default dead-man timeout) without heartbeats. */
	msleep(15500);

	if (ec_read_u8(fd, 0x0751, &v_51) != 0 || (v_51 & 0xF0U) != 0x80U ||
	    ec_read_u8(fd, 0x0786, &v_86) != 0 || v_86 != 0x0AU) {
		snprintf(detail, sizeof(detail),
			 "non-boost 0x0751 or TCC 0x0786 clobbered after >15s 51=0x%x 86=0x%x",
			 v_51, v_86);
		goto fail;
	}

	/* Teardown reset (0x0786, 0x00) must succeed without an active dead-man lease. */
	if (ec_write_u8(fd, 0x0786, 0x00) != 0) {
		snprintf(detail, sizeof(detail), "teardown 0x0786=0x00 failed without deadman");
		goto fail;
	}
	if (ec_read_u8(fd, 0x0786, &v_86) != 0 || v_86 != 0x00U ||
	    ec_read_u8(fd, 0x0751, &v_51) != 0 || (v_51 & 0xF0U) != 0x80U) {
		snprintf(detail, sizeof(detail),
			 "post-teardown readback mismatch 51=0x%x 86=0x%x", v_51, v_86);
		goto fail;
	}

	close(fd);
	fd = -1;
	msleep(200);

	/* Closing fd after non-manual writes must not clobber 0x0751. */
	obs_fd = open(UWCC_DEVICE_PATH, O_RDWR);
	if (obs_fd < 0) {
		record_result("f14_non_boost_and_tcc_no_deadman", 0, "observer open failed");
		return;
	}
	if (ec_read_u8(obs_fd, 0x0751, &v_51) != 0 || (v_51 & 0xF0U) != 0x80U) {
		close(obs_fd);
		snprintf(detail, sizeof(detail), "close(fd) clobbered non-boost 0x0751=0x%x", v_51);
		record_result("f14_non_boost_and_tcc_no_deadman", 0, detail);
		return;
	}
	if (ec_write_u8(obs_fd, 0x0751, 0x00) != 0) {
		close(obs_fd);
		record_result("f14_non_boost_and_tcc_no_deadman", 0, "cleanup 0x0751=0x00 failed");
		return;
	}
	close(obs_fd);

	record_result("f14_non_boost_and_tcc_no_deadman", 1,
		      "non_boost_0751=0x80 tcc_0786=0x0a persisted_15s=1 teardown_0786_00=1");
	return;

fail:
	if (fd >= 0)
		close(fd);
	record_result("f14_non_boost_and_tcc_no_deadman", 0, detail);
}

static void test_deadman_foreign_tgid_rejected(void)
{
	int fd = -1;
	uint64_t tok = 0;
	pid_t pid;
	int status = -1;
	char detail[256] = {0};

	fd = open(UWCC_DEVICE_PATH, O_RDWR);
	if (fd < 0) {
		record_result("deadman_foreign_tgid_rejected", 0, "open failed");
		return;
	}
	if (deadman_claim_with_retry(fd, 1, 15000, &tok) != 0) {
		close(fd);
		record_result("deadman_foreign_tgid_rejected", 0, "parent CLAIM failed");
		return;
	}

	pid = fork();
	if (pid < 0) {
		close(fd);
		record_result("deadman_foreign_tgid_rejected", 0, "fork failed");
		return;
	}
	if (pid == 0) {
		struct uwcc_heartbeat hb;
		struct uwcc_ec_reg reg;
		int hb_err = 0;
		int wr_err = 0;

		memset(&hb, 0, sizeof(hb));
		hb.seq = 2;
		hb.timeout_ms = 15000;
		hb.flags = 0;
		hb.owner_generation = tok;
		if (ioctl(fd, UWCC_IOC_HEARTBEAT, &hb) == 0)
			_exit(21);
		hb_err = errno;
		if (hb_err != ESTALE)
			_exit(22);

		memset(&reg, 0, sizeof(reg));
		reg.addr = 0x07C6;
		reg.val = 0x04;
		if (ioctl(fd, UWCC_IOC_EC_WRITE, &reg) == 0)
			_exit(23);
		wr_err = errno;
		if (wr_err != EBUSY)
			_exit(24);

		_exit(0);
	}

	if (waitpid_retry(pid, &status) != 0 || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
		close(fd);
		snprintf(detail, sizeof(detail),
			 "child foreign-TGID negative check failed (status=0x%x exit=%d)",
			 status, WIFEXITED(status) ? WEXITSTATUS(status) : -1);
		record_result("deadman_foreign_tgid_rejected", 0, detail);
		return;
	}

	close(fd);
	msleep(200);
	snprintf(detail, sizeof(detail),
		 "tok=%llu child_heartbeat=ESTALE child_manual_fan=EBUSY",
		 (unsigned long long)tok);
	record_result("deadman_foreign_tgid_rejected", 1, detail);
}

int main(void)
{
	int i;
	int all_passed = 1;

	test_probe_and_info();
	test_hwmon_telemetry();
	test_ioctl_ec_smrw_pwup_wmi_gpu_mux();
	test_deadman_c03_timeout();
	test_deadman_sigkill_restore();
	test_deadman_foreign_tgid_rejected();
	test_pm_suspend_resume_restore();
	test_f14_non_boost_and_tcc_no_deadman();

	printf("\n===UWCC_DRIVER_VM_REPORT_BEGIN===\n");
	printf("{\n");
	printf("  \"info\": {\"api_version\": %u, \"project_id\": %u, \"ec_version\": %u, \"flags\": %u},\n",
	       observed_info.api_version, observed_info.project_id,
	       observed_info.ec_version, observed_info.flags);
	printf("  \"tests\": [\n");
	if (results_overflow)
		all_passed = 0;
	for (i = 0; i < num_results; i++) {
		const char *c;
		if (!results[i].passed)
			all_passed = 0;
		printf("    {\"name\": \"");
		for (c = results[i].name; *c; c++) {
			unsigned char uc = (unsigned char)*c;
			if (uc == '"' || uc == '\\')
				printf("\\%c", uc);
			else if (uc < 0x20)
				printf("\\u%04x", uc);
			else
				putchar(uc);
		}
		printf("\", \"passed\": %s, \"detail\": \"",
		       results[i].passed ? "true" : "false");
		for (c = results[i].detail; *c; c++) {
			unsigned char uc = (unsigned char)*c;
			if (uc == '"' || uc == '\\')
				printf("\\%c", uc);
			else if (uc < 0x20)
				printf("\\u%04x", uc);
			else
				putchar(uc);
		}
		printf("\"}%s\n", (i + 1 < num_results) ? "," : "");
	}
	printf("  ],\n");
	printf("  \"all_passed\": %s\n", all_passed ? "true" : "false");
	printf("}\n");
	printf("===UWCC_DRIVER_VM_REPORT_END===\n");
	fflush(stdout);

	return all_passed ? 0 : 1;
}
