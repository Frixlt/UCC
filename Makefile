.PHONY: all dist clean distclean print-name help build check-gui-ldd rpm srpm deb arch nix

override define _NL


endef

# Guard raw (unexpanded) VERSION before any $(VERSION) expansion so CLI/env overrides
# like `make 'VERSION=1.0.0$(shell ...)'` or `make -e` fail closed without execution.
ifneq ($(findstring $$,$(value VERSION)),)
  $(error Invalid VERSION: must not contain '$$')
endif
ifneq ($(findstring $(_NL),$(value VERSION)),)
  $(error Invalid VERSION: must not contain newlines)
endif

# Extract canonical SemVer from Cargo.toml workspace (supports prereleases like 1.0.0-rc1)
VERSION := $(shell sed -n '/^\[workspace\.package\]/,/^\[/{s/^version *= *"\([^"]*\)".*/\1/p}' Cargo.toml 2>/dev/null | head -n 1)

# Fallback to CMakeLists.txt numeric version
ifeq ($(value VERSION),)
  VERSION := $(shell grep -E 'VERSION[[:space:]]+[0-9]+\.[0-9]+\.[0-9]+' CMakeLists.txt 2>/dev/null | head -1 | grep -oE '[0-9]+\.[0-9]+\.[0-9]+')
endif

# If VERSION is empty, try git tag
ifeq ($(value VERSION),)
  VERSION := $(shell git describe --tags --abbrev=0 2>/dev/null | sed 's/^v//')
endif

# Generic fallback if all version sources (Cargo.toml / CMakeLists.txt / git) are unavailable
ifeq ($(value VERSION),)
  VERSION := 1.0.0
endif

ifneq ($(findstring $$,$(value VERSION)),)
  $(error Invalid VERSION: must not contain '$$')
endif
ifneq ($(findstring $(_NL),$(value VERSION)),)
  $(error Invalid VERSION: must not contain newlines)
endif
ifneq ($(shell printf '%sX' '$(subst ','\'',$(value VERSION))' | LC_ALL=C awk 'BEGIN{ok=0} NR==1 && /^[0-9A-Za-z][0-9A-Za-z._+-]*X$$/{ok=1} NR>1{ok=0} END{if(ok) printf "ok"}'),ok)
  $(error Invalid VERSION '$(value VERSION)': must match ^[0-9A-Za-z][0-9A-Za-z._+-]*$$)
endif

# Get git hash for archive naming
override GITHASH := $(shell git rev-parse --short HEAD 2>/dev/null || echo unknown)

# Release timestamp: 0.YYYYMMDD.HHMM
override RELEASE_TS := 0.$(shell date +%Y%m%d.%H%M)

# RPM and Debian prerelease versions use tilde (~) so 1.0.0~rc1 < 1.0.0
override RPM_VERSION := $(shell printf '%s' '$(subst ','\'',$(VERSION))' | sed -E 's/-/~/; s/-/./g')
override DEB_VERSION := $(RPM_VERSION)

# Canonical release archive name matching PKGBUILD and ucc.spec: ucc-<version>.tar.gz
override DISTNAME := ucc-$(VERSION)
override ARCHIVE := $(DISTNAME).tar.gz

# Temporary directory used when creating the dist tarball
override DIST_TMPDIR := dist/$(DISTNAME)-tmp

help:
	@echo "Uniwill Control Center - Build and Package Targets"
	@echo ""
	@echo "Build targets:"
	@echo "  make build              Build the project locally"
	@echo "  make check-gui-ldd      Verify ucc-gui ldd invariants (M12.7 / ADR-01)"
	@echo "  make clean              Clean build artifacts"
	@echo ""
	@echo "Package targets:"
	@echo "  make dist               Create source tarball"
	@echo "  make rpm                Create RPM packages (Fedora/RHEL)"
	@echo "  make srpm               Create SRPM only (Fedora/RHEL)"
	@echo "  make deb                Create Debian packages (Debian/Ubuntu)"
	@echo "  make arch               Create Arch Linux package"
	@echo "  make nix                Create Nix package"
	@echo ""
	@echo "Other:"
	@echo "  make help               Show this help message"
	@echo "  make print-name         Print archive name"

all: build

build:
	cargo build --workspace --bins --release --locked --target-dir target
	cmake -S . -B build -G Ninja -DCMAKE_BUILD_TYPE=Release \
		-DCMAKE_INSTALL_PREFIX=/usr -DCMAKE_INSTALL_LIBDIR=lib \
		-DBUILD_TRAY=OFF -DBUILD_CLI=OFF -DUCC_PACKAGE_RUST_RUNTIME=ON
	cmake --build build --parallel 2

check-gui-ldd:
	bash scripts/check_gui_ldd.sh build/bin/ucc-gui

clean:
	@echo "Cleaning build artifacts..."
	@rm -rf build dist
	@find . \( -name .git -o -name target \) -prune -o -name "CMakeCache.txt" -type f -exec rm -f {} + -o -name "CMakeFiles" -type d -prune -exec rm -rf {} + 2>/dev/null || true
	@echo "Clean complete"

distclean: clean
	@echo "Removing distribution artifacts..."
	@rm -f "$(ARCHIVE)" ucc-*.tar.gz
	@rm -rf dist
	@echo "Distclean complete"

dist:
	@echo "Creating source archive: $(ARCHIVE)"
	@mkdir -p dist
	@rm -rf "$(DIST_TMPDIR)" && mkdir -p "$(DIST_TMPDIR)"
	@echo "Preparing source tree in $(DIST_TMPDIR)/ucc-$(VERSION)..."
	@VERSION="$(VERSION)" DIST_TMPDIR="$(DIST_TMPDIR)" bash -euo pipefail -c 'git archive --format=tar --prefix="ucc-$${VERSION}/" HEAD | tar xf - -C "$${DIST_TMPDIR}"'
	@printf '%s\n' "$(GITHASH)" > "$(DIST_TMPDIR)/ucc-$(VERSION)/.release-commit"
	@bash contrib/package-rust-vendor.sh "$(DIST_TMPDIR)/ucc-$(VERSION)"
	@SOURCE_DATE_EPOCH="$$(git log -1 --format=%ct HEAD 2>/dev/null || date +%s)" \
	  VERSION="$(VERSION)" DIST_TMPDIR="$(DIST_TMPDIR)" ARCHIVE="$(ARCHIVE)" \
	  LC_ALL=C bash -euo pipefail -c 'umask 022 && tar --sort=name --mtime="@$${SOURCE_DATE_EPOCH}" --owner=0 --group=0 --numeric-owner --mode=go=rX,u+rw,a-s -cf - -C "$${DIST_TMPDIR}" "ucc-$${VERSION}" | gzip -n > "dist/$${ARCHIVE}"'
	@rm -rf "$(DIST_TMPDIR)"
	@echo "Created dist/$(ARCHIVE)"
	@cd dist && sha256sum "$(ARCHIVE)" > "$(ARCHIVE).sha256"
	@echo "SHA256: $$(cat "dist/$(ARCHIVE).sha256")"

print-name:
	@printf '%s\n' "$(DISTNAME)"

rpm: dist
	@echo "Building RPM packages..."
	@mkdir -p $(addprefix dist/rpmbuild/,BUILD BUILDROOT RPMS SOURCES SPECS SRPMS)
	@cp "dist/$(ARCHIVE)" dist/rpmbuild/SOURCES/
	@# Create modified spec file with correct version, release, and source filename
	@sed -e 's/^%global dist_version .*/%global dist_version $(VERSION)/' \
	     -e 's/^Version:.*/Version:        $(RPM_VERSION)/' \
	     -e 's/^Release:.*/Release:        $(RELEASE_TS)/' \
	     -e 's/^Source0:.*/Source0:        $(ARCHIVE)/' \
	     ucc.spec > dist/rpmbuild/SPECS/ucc.spec
	@rpmbuild -ba \
		--define "_topdir $$(pwd)/dist/rpmbuild" \
		--define "_builddir %{_topdir}/BUILD" \
		--define "_rpmdir %{_topdir}/RPMS" \
		--define "_srcrpmdir %{_topdir}/SRPMS" \
		dist/rpmbuild/SPECS/ucc.spec
	@echo "RPM packages created in dist/rpmbuild/RPMS/"
	@echo "SRPM created in dist/rpmbuild/SRPMS/"

srpm: dist
	@echo "Building SRPM package..."
	@mkdir -p $(addprefix dist/rpmbuild/,BUILD BUILDROOT RPMS SOURCES SPECS SRPMS)
	@cp "dist/$(ARCHIVE)" dist/rpmbuild/SOURCES/
	@# Create modified spec file with correct version, release, and source filename
	@sed -e 's/^%global dist_version .*/%global dist_version $(VERSION)/' \
	     -e 's/^Version:.*/Version:        $(RPM_VERSION)/' \
	     -e 's/^Release:.*/Release:        $(RELEASE_TS)/' \
	     -e 's/^Source0:.*/Source0:        $(ARCHIVE)/' \
	     ucc.spec > dist/rpmbuild/SPECS/ucc.spec
	@rpmbuild -bs \
		--define "_topdir $$(pwd)/dist/rpmbuild" \
		--define "_builddir %{_topdir}/BUILD" \
		--define "_rpmdir %{_topdir}/RPMS" \
		--define "_srcrpmdir %{_topdir}/SRPMS" \
		dist/rpmbuild/SPECS/ucc.spec
	@echo "SRPM created in dist/rpmbuild/SRPMS/"

deb: dist
	@echo "Building Debian packages..."
	@mkdir -p dist/deb
	@rm -rf "dist/deb/ucc-$(VERSION)"
	@cd dist/deb && tar xzf "../$(ARCHIVE)"
	@sed -i '1s/(\([^:)]*:\)\?[^)]*)/(\1$(DEB_VERSION)+$(RELEASE_TS))/' "dist/deb/ucc-$(VERSION)/debian/changelog"
	@cd "dist/deb/ucc-$(VERSION)" && debuild -uc -us
	@echo "Debian packages created in dist/deb/"

arch:
	@echo "Building Arch Linux package..."
	@mkdir -p dist/arch
	@cp PKGBUILD ucc.install dist/arch/
	@src_dir="$$(pwd)" && cd dist/arch && UCC_SOURCE_DIR="$$src_dir" makepkg -sf --noconfirm
	@echo "Arch package created in dist/arch/"

nix:
	@echo "Building Nix package..."
	@nix build .#ucc
	@echo "Nix package built (check result symlink)"
