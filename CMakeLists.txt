# SPDX-License-Identifier: GPL-3.0-or-later

cmake_minimum_required( VERSION 3.20 )

project( ucc
  VERSION 1.2.0
  DESCRIPTION "ucc-rusted - Rust system control suite and Qt6 GUI for Uniwill/Clevo/TUXEDO laptops"
  LANGUAGES CXX
)

# Optional SemVer prerelease suffix (empty for stable releases, e.g. "rc1" for 1.0.0-rc1).
set( UCC_PRERELEASE "" )

# ---------- Version / release tag -------------------------------------------
# Detect short git commit hash; used as the RELEASE component in version.h.
find_package( Git QUIET )
if( GIT_FOUND )
  execute_process(
    COMMAND ${GIT_EXECUTABLE} -C "${CMAKE_SOURCE_DIR}" rev-parse --short HEAD
    OUTPUT_VARIABLE UCC_GIT_HASH
    OUTPUT_STRIP_TRAILING_WHITESPACE
    ERROR_QUIET
    RESULT_VARIABLE _git_result
  )
  if( NOT _git_result EQUAL 0 )
    set( UCC_GIT_HASH "" )
  endif()
else()
  set( UCC_GIT_HASH "" )
endif()

if( UCC_PRERELEASE )
  set( _ucc_ver_base "${PROJECT_VERSION}-${UCC_PRERELEASE}" )
else()
  set( _ucc_ver_base "${PROJECT_VERSION}" )
endif()
if( UCC_GIT_HASH )
  set( UCC_VERSION_FULL "${_ucc_ver_base}+${UCC_GIT_HASH}" )
else()
  set( UCC_VERSION_FULL "${_ucc_ver_base}" )
endif()

configure_file(
  "${CMAKE_SOURCE_DIR}/include/version.h.in"
  "${CMAKE_BINARY_DIR}/include/version.h"
  @ONLY
)
file( WRITE "${CMAKE_BINARY_DIR}/installed_version" "${_ucc_ver_base}\n" )

# C++ Standard
set( CMAKE_CXX_STANDARD 20 )
set( CMAKE_CXX_STANDARD_REQUIRED ON )
set( CMAKE_CXX_EXTENSIONS OFF )

# Build type
if( NOT CMAKE_BUILD_TYPE )
  set( CMAKE_BUILD_TYPE RelWithDebInfo CACHE STRING "Build type" FORCE )
endif()

# Compiler flags
option( UCC_WERROR "Treat compiler warnings as errors" OFF )

add_compile_options(
  -Wall
  -Wextra
  -Wpedantic
)
if( UCC_WERROR )
  add_compile_options( -Werror )
endif()

string(TOUPPER "${CMAKE_BUILD_TYPE}" _ucc_build_type_upper)
if(_ucc_build_type_upper STREQUAL "DEBUG")
  add_compile_options(-O0 -g3)
elseif(_ucc_build_type_upper STREQUAL "RELEASE")
  add_compile_options(-O3)
elseif(_ucc_build_type_upper STREQUAL "RELWITHDEBINFO")
  add_compile_options(-O2 -g)
endif()

# Find dependencies
find_package( Qt6 REQUIRED COMPONENTS
  Core
  DBus
  Gui
  Widgets
)

include( GNUInstallDirs )
set( CMAKE_AUTOMOC ON )

# Options
option( BUILD_GUI "Build the main GUI application" ON )
option( BUILD_CLI "Legacy C++ CLI (removed in M13.7-M13.8; replaced by Rust ucc-cli)" OFF )
option( BUILD_DESKTOP_TRAY "Legacy C++ desktop tray (removed in M13.7-M13.8; replaced by Rust ucc-desktop-tray)" OFF )
option( BUILD_TRAY "Build the system tray applet (legacy, removed per ADR-03)" OFF )
option( BUILD_SESSION_AGENT "Legacy C++ session agent (removed in M13.7-M13.8; replaced by Rust ucc-session-agent)" OFF )
option( BUILD_GNOME "Install the GNOME Shell extension" ON )
option( BUILD_TESTS "Build the unit test suite" OFF )
option( UCC_PACKAGE_RUST_RUNTIME "Install Qt GUI and integration files for the Rust runtime" OFF )
set( UCC_AUTOSTART_DIR "${CMAKE_INSTALL_FULL_SYSCONFDIR}/xdg/autostart" CACHE STRING "XDG autostart destination" )
option( UCC_READ_ONLY_PREVIEW "Block hardware/settings writes in prototype clients" OFF )

if( BUILD_TRAY )
  message( WARNING "BUILD_TRAY is deprecated and ignored: legacy Plasma C++ tray was removed in M13.7-M13.8 per ADR-03." )
endif()

# Shared output layout so clients, tests and gallery capture use the same paths.
set( CMAKE_RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin" )
set( CMAKE_LIBRARY_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/lib" )
set( CMAKE_ARCHIVE_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/lib" )

# Conditionally find Qt6::Test if tests are enabled
if( BUILD_TESTS )
  find_package( Qt6 REQUIRED COMPONENTS Test )
endif()

# Include directories (source headers + generated version.h + libucc-dbus)
include_directories(
  ${CMAKE_SOURCE_DIR}/include
  ${CMAKE_BINARY_DIR}/include
  ${CMAKE_SOURCE_DIR}/libucc-dbus
)

# Interface targets
# User-initiated tray activation on Wayland uses native Qt6 XDG_ACTIVATION_TOKEN
# forwarding (ADR-01 / M12.7: ucc-gui must never link KF6WindowSystem).
add_library(ucc-window-activation INTERFACE)
add_library(ucc-native-tray INTERFACE)

# Optional native backdrop blur on X11 compositors that implement the blur protocol.
find_package(PkgConfig QUIET)
if(PkgConfig_FOUND)
  pkg_check_modules(UCC_XCB QUIET IMPORTED_TARGET GLOBAL xcb)
endif()

# Subdirectories (Rust runtime binaries are built via Cargo; CMake builds libucc-dbus + ucc-gui + tests)
add_subdirectory( libucc-dbus )

# Guard on EXISTS so ucc-desktop/ can be removed cleanly once ucc-desktop-support moves into ucc-gui/.
if( (BUILD_GUI OR BUILD_TESTS) AND EXISTS "${CMAKE_SOURCE_DIR}/ucc-desktop/CMakeLists.txt" )
  add_subdirectory( ucc-desktop )
endif()

if( BUILD_GUI )
  add_subdirectory( ucc-gui )
endif()

if( BUILD_TESTS )
  enable_testing()
  add_subdirectory( tests )
endif()

# ---------- Shared system integration assets (detached from legacy C++ uccd) ----------
# Systemd service files (deduplicate legacy uccd-pre-sleep.service as a symlink)
if( EXISTS "${CMAKE_SOURCE_DIR}/uccd/uccd.service" AND EXISTS "${CMAKE_SOURCE_DIR}/uccd/uccd-sleep.service" )
  install( FILES
    uccd/uccd.service
    uccd/uccd-sleep.service
    DESTINATION lib/systemd/system
  )
  install( CODE [==[
    file(MAKE_DIRECTORY "$ENV{DESTDIR}${CMAKE_INSTALL_PREFIX}/lib/systemd/system")
    file(REMOVE "$ENV{DESTDIR}${CMAKE_INSTALL_PREFIX}/lib/systemd/system/uccd-pre-sleep.service")
    execute_process(
      COMMAND "${CMAKE_COMMAND}" -E create_symlink
        uccd-sleep.service
        "$ENV{DESTDIR}${CMAKE_INSTALL_PREFIX}/lib/systemd/system/uccd-pre-sleep.service"
      RESULT_VARIABLE _ucc_symlink_res
    )
    if(NOT _ucc_symlink_res EQUAL 0)
      message(FATAL_ERROR "Failed to create uccd-pre-sleep.service symlink (exit ${_ucc_symlink_res})")
    endif()
  ]==] )
endif()

# User systemd units for Rust tray and session agent
if( EXISTS "${CMAKE_SOURCE_DIR}/packaging/systemd/ucc-desktop-tray.service"
    AND EXISTS "${CMAKE_SOURCE_DIR}/packaging/systemd/ucc-session-agent.service" )
  install( FILES
    packaging/systemd/ucc-desktop-tray.service
    packaging/systemd/ucc-session-agent.service
    DESTINATION lib/systemd/user
  )
endif()

# D-Bus system activation service
if( EXISTS "${CMAKE_SOURCE_DIR}/uccd/com.uniwill.uccd.service" )
  install( FILES uccd/com.uniwill.uccd.service
    DESTINATION share/dbus-1/system-services
  )
endif()

# D-Bus policy file to allow user access
if( EXISTS "${CMAKE_SOURCE_DIR}/uccd/com.uniwill.uccd.conf" )
  install( FILES uccd/com.uniwill.uccd.conf
    DESTINATION share/dbus-1/system.d
  )
endif()

# Polkit policy file for authorization
if( EXISTS "${CMAKE_SOURCE_DIR}/uccd/com.uniwill.uccd.policy" )
  install( FILES uccd/com.uniwill.uccd.policy
    DESTINATION share/polkit-1/actions
  )
endif()

# Installed version marker matching CARGO_PKG_VERSION (for GetDriverHealthJSON #50)
install( FILES "${CMAKE_BINARY_DIR}/installed_version"
  DESTINATION share/ucc
)

# Daemon manpage
if( EXISTS "${CMAKE_SOURCE_DIR}/uccd/uccd.8" )
  install( FILES uccd/uccd.8
    DESTINATION ${CMAKE_INSTALL_MANDIR}/man8
  )
endif()

# XDG autostart desktop entries for Rust desktop/session helpers
if( EXISTS "${CMAKE_SOURCE_DIR}/ucc-desktop/ucc-desktop-tray.desktop" )
  install( FILES ucc-desktop/ucc-desktop-tray.desktop
    DESTINATION ${UCC_AUTOSTART_DIR}
  )
endif()

if( EXISTS "${CMAKE_SOURCE_DIR}/ucc-session/ucc-session-agent.desktop" )
  install( FILES ucc-session/ucc-session-agent.desktop
    DESTINATION ${UCC_AUTOSTART_DIR}
  )
endif()

install(FILES LICENSE COPYING THIRD_PARTY.md PROJECT_ORIGINS.md README.md README.ru.md CHANGELOG.md DESTINATION share/doc/ucc)
install(FILES docs/BUILDING.md docs/COMPARISON.md docs/TESTING.md DESTINATION share/doc/ucc/docs)

# Install GNOME Shell extension
if( BUILD_GNOME )
  set( _gnome_ext_dir "share/gnome-shell/extensions/ucc@uniwill.com" )
  install( FILES
    ucc-gnome/metadata.json
    ucc-gnome/extension.js
    ucc-gnome/uccdClient.js
    ucc-gnome/stylesheet.css
    DESTINATION ${_gnome_ext_dir}
  )
endif()

# Icon install (scalable SVGs)
install(FILES
  icons/ucc-gui.svg
  icons/ucc-tray.svg
  DESTINATION share/icons/hicolor/scalable/apps
)

# Install PNGs to correct hicolor subdirectories
install(FILES icons/ucc-gui_16.png   DESTINATION share/icons/hicolor/16x16/apps RENAME ucc-gui.png)
install(FILES icons/ucc-gui_24.png   DESTINATION share/icons/hicolor/24x24/apps RENAME ucc-gui.png)
install(FILES icons/ucc-gui_32.png   DESTINATION share/icons/hicolor/32x32/apps RENAME ucc-gui.png)
install(FILES icons/ucc-gui_48.png   DESTINATION share/icons/hicolor/48x48/apps RENAME ucc-gui.png)
install(FILES icons/ucc-gui_64.png   DESTINATION share/icons/hicolor/64x64/apps RENAME ucc-gui.png)
install(FILES icons/ucc-gui_128.png  DESTINATION share/icons/hicolor/128x128/apps RENAME ucc-gui.png)
install(FILES icons/ucc-tray_16.png  DESTINATION share/icons/hicolor/16x16/apps RENAME ucc-tray.png)
install(FILES icons/ucc-tray_24.png  DESTINATION share/icons/hicolor/24x24/apps RENAME ucc-tray.png)
install(FILES icons/ucc-tray_32.png  DESTINATION share/icons/hicolor/32x32/apps RENAME ucc-tray.png)
install(FILES icons/ucc-tray_48.png  DESTINATION share/icons/hicolor/48x48/apps RENAME ucc-tray.png)
install(FILES icons/ucc-tray_64.png  DESTINATION share/icons/hicolor/64x64/apps RENAME ucc-tray.png)
install(FILES icons/ucc-tray_128.png DESTINATION share/icons/hicolor/128x128/apps RENAME ucc-tray.png)

# Summary
message(STATUS "")
message(STATUS "=== Uniwill Control Center Build Configuration ===")
message(STATUS "  Version:            ${UCC_VERSION_FULL}")
message(STATUS "  Build type:         ${CMAKE_BUILD_TYPE}")
message(STATUS "  C++ Standard:       ${CMAKE_CXX_STANDARD}")
message(STATUS "  Warnings as errors: ${UCC_WERROR}")
message(STATUS "  Qt Version:         ${Qt6_VERSION}")
message(STATUS "")
message(STATUS "  Components:")
message(STATUS "    DBus Library:     ON")
message(STATUS "    GUI App:          ${BUILD_GUI}")
message(STATUS "    GNOME Ext:        ${BUILD_GNOME}")
message(STATUS "    Unit Tests:       ${BUILD_TESTS}")
message(STATUS "")
message(STATUS "  Install prefix:     ${CMAKE_INSTALL_PREFIX}")
message(STATUS "===================================================")
message(STATUS "")
