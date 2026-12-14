# SPDX-License-Identifier: GPL-2.0-only
# Out-of-tree and DKMS Makefile for uwcc-rs (Linux 7.3+, CONFIG_RUST=y).

KVER       ?= $(shell uname -r)
KVER       := $(KVER)
KDIR       ?= /lib/modules/$(KVER)/build
KDIR       := $(KDIR)
SRC_DIR    := $(CURDIR)
HAS_SPACES := $(if $(word 2,$(SRC_DIR)),y,)
KCONFIG    := $(shell if [ -n "$(KDIR)" ] && [ -f "$(KDIR)/.config" ]; then printf '%s' "$(KDIR)/.config"; elif [ -n "$(KDIR)" ] && [ -f "$(KDIR)/include/config/auto.conf" ]; then printf '%s' "$(KDIR)/include/config/auto.conf"; fi)

ifeq ($(origin LLVM),undefined)
  ifneq ($(KCONFIG),)
    ifeq ($(shell grep -qs '^CONFIG_CC_IS_CLANG=y' "$(KCONFIG)" && echo y),y)
      LLVM := 1
      export LLVM
    endif
  endif
endif

PACKAGE_NAME    := uwcc-rs
PACKAGE_VERSION ?= $(shell sed -n 's/^PACKAGE_VERSION="\([^"]*\)"/\1/p' "$(SRC_DIR)/dkms.conf")
ifneq ($(filter dkms-install dkms-remove,$(MAKECMDGOALS)),)
  PACKAGE_VERSION := $(PACKAGE_VERSION)
endif
DKMS_SRC_DIR    = /usr/src/$(PACKAGE_NAME)-$(PACKAGE_VERSION)

.PHONY: all modules clean install modules_install check-rust dkms-install dkms-remove

all: modules

check-rust:
	@if [ ! -d "$(KDIR)" ]; then \
		echo "ERROR: Kernel build directory not found: $(KDIR)" >&2; \
		exit 1; \
	fi
	@if [ -n "$(KCONFIG)" ] && [ -f "$(KCONFIG)" ] && ! grep -q '^CONFIG_RUST=y' "$(KCONFIG)"; then \
		echo "ERROR: Target kernel $(KDIR) does not have CONFIG_RUST=y enabled." >&2; \
		exit 1; \
	fi

ifeq ($(HAS_SPACES),y)
modules: check-rust
	@set -eu; \
	STAGE_BASE="$${TMPDIR:-/tmp}"; \
	case "$$STAGE_BASE" in /*) ;; *) STAGE_BASE=/tmp ;; esac; \
	case "$$STAGE_BASE" in *[[:space:]]*) STAGE_BASE=/tmp ;; esac; \
	[ -d "$$STAGE_BASE" ] || STAGE_BASE=/tmp; \
	STAGE_DIR=$$(mktemp -d "$$STAGE_BASE/uwcc-rs-build.XXXXXX"); \
	trap 'rm -rf "$$STAGE_DIR"' EXIT; \
	trap 'rm -rf "$$STAGE_DIR"; exit 130' INT; \
	trap 'rm -rf "$$STAGE_DIR"; exit 143' TERM; \
	trap 'rm -rf "$$STAGE_DIR"; exit 129' HUP; \
	mkdir -p "$$STAGE_DIR/include/uapi" "$$STAGE_DIR/src"; \
	cp -a "$(SRC_DIR)/Kbuild" "$(SRC_DIR)/Makefile" "$(SRC_DIR)/dkms.conf" "$$STAGE_DIR/"; \
	cp -a "$(SRC_DIR)/include/uapi/uwcc.h" "$$STAGE_DIR/include/uapi/"; \
	cp -a "$(SRC_DIR)/src/." "$$STAGE_DIR/src/"; \
	echo "uwcc-rs: source path contains spaces; staging kbuild in $$STAGE_DIR"; \
	TMPDIR="$$STAGE_BASE" $(MAKE) -C "$(KDIR)" M="$$STAGE_DIR" modules; \
	for art in uwcc_rs.ko Module.symvers modules.order; do \
		if [ -f "$$STAGE_DIR/$$art" ]; then \
			cp -a "$$STAGE_DIR/$$art" "$(SRC_DIR)/"; \
		fi; \
	done

modules_install: check-rust
	@set -eu; \
	STAGE_BASE="$${TMPDIR:-/tmp}"; \
	case "$$STAGE_BASE" in /*) ;; *) STAGE_BASE=/tmp ;; esac; \
	case "$$STAGE_BASE" in *[[:space:]]*) STAGE_BASE=/tmp ;; esac; \
	[ -d "$$STAGE_BASE" ] || STAGE_BASE=/tmp; \
	STAGE_DIR=$$(mktemp -d "$$STAGE_BASE/uwcc-rs-build.XXXXXX"); \
	trap 'rm -rf "$$STAGE_DIR"' EXIT; \
	trap 'rm -rf "$$STAGE_DIR"; exit 130' INT; \
	trap 'rm -rf "$$STAGE_DIR"; exit 143' TERM; \
	trap 'rm -rf "$$STAGE_DIR"; exit 129' HUP; \
	mkdir -p "$$STAGE_DIR/include/uapi" "$$STAGE_DIR/src"; \
	cp -a "$(SRC_DIR)/Kbuild" "$(SRC_DIR)/Makefile" "$(SRC_DIR)/dkms.conf" "$$STAGE_DIR/"; \
	cp -a "$(SRC_DIR)/include/uapi/uwcc.h" "$$STAGE_DIR/include/uapi/"; \
	cp -a "$(SRC_DIR)/src/." "$$STAGE_DIR/src/"; \
	echo "uwcc-rs: source path contains spaces; staging kbuild install in $$STAGE_DIR"; \
	TMPDIR="$$STAGE_BASE" $(MAKE) -C "$(KDIR)" M="$$STAGE_DIR" modules; \
	TMPDIR="$$STAGE_BASE" $(MAKE) -C "$(KDIR)" M="$$STAGE_DIR" modules_install; \
	if [ -z "$${INSTALL_MOD_PATH:-}" ]; then depmod -a "$(KVER)"; fi

clean:
	rm -rf "$(SRC_DIR)/uwcc_rs.ko" "$(SRC_DIR)/Module.symvers" "$(SRC_DIR)/modules.order" \
		"$(SRC_DIR)"/*.o "$(SRC_DIR)"/*.mod* "$(SRC_DIR)"/.*.cmd "$(SRC_DIR)/.tmp_versions" \
		"$(SRC_DIR)/src"/*.o "$(SRC_DIR)/src"/*.mod* "$(SRC_DIR)/src"/.*.cmd "$(SRC_DIR)/src"/*.rmeta "$(SRC_DIR)/src"/*.d
else
modules: check-rust
	$(MAKE) -C "$(KDIR)" M="$(SRC_DIR)" modules

modules_install: modules
	$(MAKE) -C "$(KDIR)" M="$(SRC_DIR)" modules_install
	@if [ -z "$${INSTALL_MOD_PATH:-}" ]; then depmod -a "$(KVER)"; fi

clean:
	$(MAKE) -C "$(KDIR)" M="$(SRC_DIR)" clean
endif

install: modules_install

dkms-install:
	@test -n "$(PACKAGE_VERSION)" || { echo "ERROR: PACKAGE_VERSION is empty" >&2; exit 1; }
	install -d "$(DKMS_SRC_DIR)/include/uapi" "$(DKMS_SRC_DIR)/src"
	install -m 0644 "$(SRC_DIR)/Kbuild" "$(SRC_DIR)/Makefile" "$(SRC_DIR)/dkms.conf" "$(DKMS_SRC_DIR)/"
	install -m 0644 "$(SRC_DIR)/include/uapi/uwcc.h" "$(DKMS_SRC_DIR)/include/uapi/"
	install -m 0644 \
		"$(SRC_DIR)/src/acpi_shim.c" \
		"$(SRC_DIR)/src/acpi_shim.h" \
		"$(SRC_DIR)/src/uwcc_rs.rs" \
		"$(SRC_DIR)/src/ring_buffer.rs" \
		"$(SRC_DIR)/src/validation.rs" \
		"$(SRC_DIR)/src/validation_gen.rs" \
		"$(DKMS_SRC_DIR)/src/"
	dkms add -m "$(PACKAGE_NAME)" -v "$(PACKAGE_VERSION)"
	dkms build -m "$(PACKAGE_NAME)" -v "$(PACKAGE_VERSION)" -k "$(KVER)"
	dkms install -m "$(PACKAGE_NAME)" -v "$(PACKAGE_VERSION)" -k "$(KVER)"

dkms-remove:
	@test -n "$(PACKAGE_VERSION)" || { echo "ERROR: PACKAGE_VERSION is empty" >&2; exit 1; }
	dkms remove -m "$(PACKAGE_NAME)" -v "$(PACKAGE_VERSION)" --all || true
	rm -rf "$(DKMS_SRC_DIR)"
