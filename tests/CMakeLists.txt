# SPDX-License-Identifier: GPL-3.0-or-later
# Unit test suite — uses Qt Test (Qt6::Test)

set( CMAKE_AUTOMOC ON )

if( UCC_READ_ONLY_PREVIEW )
  add_compile_definitions( UCC_READ_ONLY_PREVIEW )
endif()

# ---------- helper function -------------------------------------------------
# ucc_add_test( <name> <source> [LINK_LIBS lib1 lib2 ...] )
#
# Creates an executable, links Qt6::Test + any extra libs, and registers it
# with CTest.
function( ucc_add_test TEST_NAME TEST_SOURCE )
  cmake_parse_arguments( ARG "" "" "LINK_LIBS" ${ARGN} )

  add_executable( ${TEST_NAME} ${TEST_SOURCE} )

  target_include_directories( ${TEST_NAME} PRIVATE
    ${CMAKE_SOURCE_DIR}/include
    ${CMAKE_BINARY_DIR}/include
    ${CMAKE_SOURCE_DIR}/libucc-dbus
  )

  target_link_libraries( ${TEST_NAME} PRIVATE
    Qt6::Core
    Qt6::Test
    ${ARG_LINK_LIBS}
  )

  add_test( NAME ${TEST_NAME} COMMAND ${TEST_NAME} )
endfunction()

# ---------- ucc-desktop-support tests (retained while ucc-gui links ucc-desktop-support) ----------

if(TARGET ucc-desktop-support)
  ucc_add_test(test_session_telemetry test_session_telemetry.cpp LINK_LIBS ucc-desktop-support)
  ucc_add_test(test_process_terminator test_process_terminator.cpp LINK_LIBS ucc-desktop-support)
endif()

# ---------- Python tests (deployment, migration, packaging, Rust ucc-import-check) ----------

find_package(Python3 3.11 REQUIRED COMPONENTS Interpreter)
find_program(BASH_EXECUTABLE bash REQUIRED)
add_test(
  NAME test_import_check
  COMMAND ${BASH_EXECUTABLE} "${CMAKE_SOURCE_DIR}/tests/run_import_check_test.sh"
    "${Python3_EXECUTABLE}" "${CMAKE_SOURCE_DIR}"
)
add_test(NAME test_sleep_install COMMAND ${Python3_EXECUTABLE} -B ${CMAKE_CURRENT_SOURCE_DIR}/test_sleep_install.py)
add_test(NAME test_contrib_packaging COMMAND ${Python3_EXECUTABLE} -B ${CMAKE_CURRENT_SOURCE_DIR}/test_contrib_packaging.py)
add_test(NAME test_badge_stats COMMAND ${Python3_EXECUTABLE} -B ${CMAKE_CURRENT_SOURCE_DIR}/test_badge_stats.py)
add_test(NAME test_arch_docs COMMAND ${Python3_EXECUTABLE} -B ${CMAKE_CURRENT_SOURCE_DIR}/test_arch_docs.py)
add_test(NAME test_pkgbuild_sha_only COMMAND ${Python3_EXECUTABLE} -B ${CMAKE_CURRENT_SOURCE_DIR}/test_pkgbuild_sha_only.py)

# ---------- GNOME Shell extension tests ----------

option(UCC_STRICT_TEST_DEPS "Fail if optional test runners are missing" OFF)
set(UCC_SESSION_AGENT_BIN "" CACHE FILEPATH "Explicit path to prebuilt Rust ucc-session-agent executable for Qt audit tests")
if(UCC_STRICT_TEST_DEPS)
  set(_UCC_MISSING_TEST_DEP_LEVEL FATAL_ERROR)
else()
  set(_UCC_MISSING_TEST_DEP_LEVEL WARNING)
endif()

find_program(GJS_EXECUTABLE gjs)
find_program(DBUS_RUN_SESSION_EXECUTABLE dbus-run-session)
find_program(NODE_EXECUTABLE node)

if(GJS_EXECUTABLE AND DBUS_RUN_SESSION_EXECUTABLE)
  add_test(NAME test_gnome_async COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- ${BASH_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/run_gnome_async_test.sh ${GJS_EXECUTABLE})
else()
  message(${_UCC_MISSING_TEST_DEP_LEVEL} "Skipping test_gnome_async: gjs or dbus-run-session not found")
endif()

if(NODE_EXECUTABLE)
  add_test(NAME test_gnome_launch COMMAND ${NODE_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/test_gnome_launch.cjs)
  add_test(NAME test_gnome_refresh COMMAND ${NODE_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/test_gnome_refresh.cjs)
  add_test(NAME test_gnome_extension_contracts COMMAND ${NODE_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/test_gnome_extension_contracts.cjs)
else()
  message(${_UCC_MISSING_TEST_DEP_LEVEL} "Skipping GNOME Node.js extension tests (test_gnome_launch, test_gnome_refresh, test_gnome_extension_contracts): node not found")
endif()

# ---------- Qt6 GUI & Rust interop tests ----------

if(DBUS_RUN_SESSION_EXECUTABLE AND BUILD_GUI)
  find_package(Qt6 REQUIRED COMPONENTS Widgets Charts)
  set(CMAKE_AUTORCC ON)

  set(UCC_GUI_AUDIT_SOURCES
    ${CMAKE_SOURCE_DIR}/ucc-gui/inc/CpuCoreSelectionWidget.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/FanControlTab.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/FanControlTab.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/FanCurveEditorWidget.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/FanCurveEditorWidget.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/PumpCurveEditorWidget.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/PumpCurveEditorWidget.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/ProfileManager.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/ProfileManager.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/SystemMonitor.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/SystemMonitor.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/DashboardTab.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/DashboardTab.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/MonitorTab.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/MonitorTab.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/resources/fluent.qrc
    ${CMAKE_SOURCE_DIR}/ucc-gui/resources/legal.qrc
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/AboutPage.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/AboutPage.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/AppLogging.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/AppLogging.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/NotificationCenter.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/NotificationCenter.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/FluentEntrance.cpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/FluentSidebar.cpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/FluentTheme.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/FluentTheme.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/MainWindow.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/MainWindow.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/PowerDevicesTab.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/PowerDevicesTab.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/LightbarTab.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/LightbarTab.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/KeyboardTab.cpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/KeyboardVisualizerWidget.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/KeyboardVisualizerWidget.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/HardwareTab.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/inc/HardwareTab.hpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/AssignKeyZones.cpp ${CMAKE_SOURCE_DIR}/ucc-gui/src/DetectLayout.cpp)

  if(TARGET ucc-desktop-support OR TARGET ucc-desktop-tray-support)
    add_library(ucc_gui_test_objects OBJECT ${UCC_GUI_AUDIT_SOURCES})
    target_include_directories(ucc_gui_test_objects PRIVATE ${CMAKE_SOURCE_DIR}/ucc-gui/inc ${CMAKE_SOURCE_DIR}/include ${CMAKE_SOURCE_DIR}/libucc-dbus)
    target_link_libraries(ucc_gui_test_objects PRIVATE ucc-dbus Qt6::Widgets Qt6::Charts ucc-window-activation)
    if(TARGET ucc-desktop-support)
      target_link_libraries(ucc_gui_test_objects PRIVATE ucc-desktop-support)
    endif()
    if(TARGET PkgConfig::UCC_XCB)
      target_link_libraries(ucc_gui_test_objects PRIVATE PkgConfig::UCC_XCB)
      target_compile_definitions(ucc_gui_test_objects PRIVATE UCC_HAS_X11_BLUR)
    endif()
  endif()

  if(TARGET ucc-desktop-tray-support)
    add_executable(test_gui_audit
      test_gui_audit/AuditDaemon.hpp
      test_gui_audit/GuiAudit.hpp
      test_gui_audit/main.cpp
      test_gui_audit/profiles_and_cpu.cpp
      test_gui_audit/dashboard_and_cooling.cpp
      test_gui_audit/lighting_and_devices.cpp
      test_gui_audit/monitor_and_theme.cpp
      test_gui_audit/preview_and_gallery.cpp)
    target_include_directories(test_gui_audit PRIVATE ${CMAKE_SOURCE_DIR}/ucc-gui/inc ${CMAKE_SOURCE_DIR}/include ${CMAKE_SOURCE_DIR}/libucc-dbus)
    target_link_libraries(test_gui_audit PRIVATE ucc_gui_test_objects ucc-desktop-tray-support ucc-dbus Qt6::Widgets Qt6::Charts Qt6::Test ucc-window-activation)
    add_dependencies(test_gui_audit ucc-gui)
    set(_ucc_session_agent_bin "")
    if(NOT "${UCC_SESSION_AGENT_BIN}" STREQUAL "")
      cmake_path(ABSOLUTE_PATH UCC_SESSION_AGENT_BIN BASE_DIRECTORY "${CMAKE_SOURCE_DIR}" NORMALIZE OUTPUT_VARIABLE _ucc_session_agent_bin)
      if(NOT EXISTS "${_ucc_session_agent_bin}" OR IS_DIRECTORY "${_ucc_session_agent_bin}")
        message(FATAL_ERROR "UCC_SESSION_AGENT_BIN does not point to an existing executable file: ${_ucc_session_agent_bin}")
      endif()
      if(UNIX)
        execute_process(COMMAND test -x "${_ucc_session_agent_bin}" RESULT_VARIABLE _ucc_agent_exec_rc)
        if(NOT _ucc_agent_exec_rc STREQUAL "0")
          message(FATAL_ERROR "UCC_SESSION_AGENT_BIN is not executable: ${_ucc_session_agent_bin}")
        endif()
      endif()
    else()
      # Auto-discover a freshly built ucc-session-agent strictly within the
      # configured Cargo target tree (honoring CARGO_TARGET_DIR and
      # CARGO_BUILD_TARGET; preferring the newer of release and debug, with
      # release winning ties). Never search $PATH.
      if(NOT "$ENV{CARGO_TARGET_DIR}" STREQUAL "")
        set(_ucc_cargo_target_dir_raw "$ENV{CARGO_TARGET_DIR}")
        cmake_path(ABSOLUTE_PATH _ucc_cargo_target_dir_raw BASE_DIRECTORY "${CMAKE_SOURCE_DIR}" NORMALIZE OUTPUT_VARIABLE _ucc_cargo_target_dir)
      else()
        set(_ucc_cargo_target_dir "${CMAKE_SOURCE_DIR}/target")
      endif()
      set(_ucc_cargo_triple_sub "")
      if(NOT "$ENV{CARGO_BUILD_TARGET}" STREQUAL "")
        set(_ucc_cargo_triple_sub "/$ENV{CARGO_BUILD_TARGET}")
      endif()
      foreach(_ucc_agent_candidate IN ITEMS
        "${_ucc_cargo_target_dir}${_ucc_cargo_triple_sub}/debug/ucc-session-agent"
        "${_ucc_cargo_target_dir}${_ucc_cargo_triple_sub}/release/ucc-session-agent"
      )
        if(EXISTS "${_ucc_agent_candidate}" AND NOT IS_DIRECTORY "${_ucc_agent_candidate}")
          if(UNIX)
            execute_process(COMMAND test -x "${_ucc_agent_candidate}" RESULT_VARIABLE _ucc_agent_exec_rc)
            if(NOT _ucc_agent_exec_rc STREQUAL "0")
              continue()
            endif()
          endif()
          if("${_ucc_session_agent_bin}" STREQUAL "")
            set(_ucc_session_agent_bin "${_ucc_agent_candidate}")
          elseif("${_ucc_agent_candidate}" IS_NEWER_THAN "${_ucc_session_agent_bin}")
            set(_ucc_session_agent_bin "${_ucc_agent_candidate}")
          endif()
        endif()
      endforeach()
    endif()

    if(NOT "${_ucc_session_agent_bin}" STREQUAL "")
      set(_ucc_staged_session_agent "${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/ucc-session-agent")
      file(REAL_PATH "${_ucc_session_agent_bin}" _ucc_session_agent_bin_real)
      set(_ucc_staged_session_agent_real "")
      if(EXISTS "${_ucc_staged_session_agent}")
        file(REAL_PATH "${_ucc_staged_session_agent}" _ucc_staged_session_agent_real BASE_DIRECTORY "${CMAKE_BINARY_DIR}")
      endif()
      if("${_ucc_session_agent_bin_real}" STREQUAL "${_ucc_staged_session_agent_real}")
        message(STATUS "ucc-session-agent is already at staged path: ${_ucc_staged_session_agent_real}")
      else()
        add_custom_command(
          OUTPUT "${_ucc_staged_session_agent}"
          COMMAND ${CMAKE_COMMAND} -E make_directory "${CMAKE_RUNTIME_OUTPUT_DIRECTORY}"
          COMMAND ${CMAKE_COMMAND} -E copy
            "${_ucc_session_agent_bin}"
            "${_ucc_staged_session_agent}"
          DEPENDS "${_ucc_session_agent_bin}"
          COMMENT "Staging prebuilt ucc-session-agent for test_gui_audit"
          VERBATIM
        )
        add_custom_target(stage_ucc_session_agent DEPENDS "${_ucc_staged_session_agent}")
        add_dependencies(test_gui_audit stage_ucc_session_agent)
      endif()
    elseif(UCC_STRICT_TEST_DEPS)
      message(FATAL_ERROR "UCC_STRICT_TEST_DEPS=ON requires -DUCC_SESSION_AGENT_BIN=<path> for test_gui_audit (sessionAgentRelaysOnlyNotificationEvents)")
    else()
      message(WARNING "UCC_SESSION_AGENT_BIN not set; sessionAgentRelaysOnlyNotificationEvents will skip locally unless ucc-session-agent is staged next to test_gui_audit")
    endif()
    add_test(NAME test_gui_audit_profiles_cpu COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- ${BASH_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/run_gui_audit_test.sh $<TARGET_FILE:test_gui_audit>
      desktopPreferenceImportDoesNotContactTheDaemon
      profileRefreshRateSavesAndChargingLivesOutsideProfiles
      individualCpuSelectionSavesIdsAndPreservesKernelLockedCpu
      profilesUseOneCompactSelector
      ctgpSliderGuardsUnavailableAndInvertedBounds
      profilePayloadPreservesManualWaterCoolerValues
      batterySettingsRaisesWindowSetsEndBeforeStart
      fanControlPumpComboFindsDiscreteIntCodes
      displayBrightnessCommitsOnReleaseAndIgnoresMonitorDuringDrag
      applyFailureDoesNotClaimSuccessOrSendWaterCooler
      asyncApplyAllowsImmediateWindowCloseWithoutLateWaterCooler
      rejectedProfileSelectionKeepsPreviousActiveProfile
      slowSetActiveProfileDoesNotBlockEventLoop
      issue71ProfileStartupAndSaveDoNotBlockUiEventLoop
      prepareForSleepResumeSetsSidebarStatus
      watercoolCrosshairsStayVisibleAcrossTabsAndPartialReads
      deviceSupportStatusDistinguishesOfflineFromUnsupported)
    add_test(NAME test_gui_audit_dashboard_cooling COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- ${BASH_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/run_gui_audit_test.sh $<TARGET_FILE:test_gui_audit>
      dashboardWaterCoolerSelectors
      dashboardSelectionsApplyImmediatelyFromAuto
      displayingManualControlsMustNotStopCooling
      waterPollingIsAsyncAndPreservesValuesOnFailure
      dashboardBoundsOverlappingReads
      dashboardShowsDriverFailureAndClearsAfterRecovery
      powerPolicySignalReachesClientWithoutPolling)
    add_test(NAME test_gui_audit_lighting_devices COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- ${BASH_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/run_gui_audit_test.sh $<TARGET_FILE:test_gui_audit>
      standaloneTrayShowsModesAndHonorsCommandFailures
      batteryAndProcessPageStaysReadOnlyUntilConfirmed
      sessionAgentRelaysOnlyNotificationEvents
      lightbarKeepsSourceValuesAndRejectsFailedCommands
      calibratedKeyboardKeepsPhysicalLedIdentities
      sparseKeyboardZonesKeepSavedPhysicalIndices
      deviceMatrixKeepsThreeIndependentModes
      rejectedPolicyCommandsAreNotReportedAsSuccessful)
    add_test(NAME test_gui_audit_monitor_theme COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- ${BASH_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/run_gui_audit_test.sh $<TARGET_FILE:test_gui_audit>
      themeCycleAndAutomaticScheme
      themeChangesPreserveTelemetryAndKeyboardColors
      chartBoundsOverlappingReadsAndHonorsPause
      monitorScrollsBetweenFetchesAndFreezesOnPause
      sidebarNavigationPreservesPages
      overviewRowsAlignWithExtraGpuMetadata
      monitorPowerAxisUsesLaptopRange
      pageEntranceFinishesAfterRapidNavigation
      pageEntranceUsesCurrentThemeCanvas
      entranceCanBeDisabledAndPreservesEditorFocus
      readUccdBatchBoundsConcurrencyAndCompletesAllMethods
      monitorTabPreservesLateCrossProducerPointsWithoutDuplicates)
    add_test(NAME test_gui_audit_preview_gallery COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- ${BASH_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/run_gui_audit_test.sh $<TARGET_FILE:test_gui_audit>
      aboutLoggingPreferenceAndFolderAction
      aboutBuildCreditsAndBundledLicense
      notificationHistoryAndReadControls
      renderReleaseGallery
      renderReferencePages
      keyboardSelectionDoesNotChangeBacklight
      previewMustNotSaveLocalMonitorPreferences
      previewMustBlockEveryWritePath
      aboutTabStaysPinnedToSidebarBottom)

    add_executable(test_gui_regressions test_gui_regressions.cpp)
    target_include_directories(test_gui_regressions PRIVATE ${CMAKE_SOURCE_DIR}/ucc-gui/inc ${CMAKE_SOURCE_DIR}/include ${CMAKE_SOURCE_DIR}/libucc-dbus)
    target_compile_definitions(test_gui_regressions PRIVATE "UCC_REPO_SOURCE_DIR=\"${CMAKE_SOURCE_DIR}\"")
    target_link_libraries(test_gui_regressions PRIVATE ucc_gui_test_objects ucc-desktop-tray-support ucc-dbus Qt6::Widgets Qt6::Charts Qt6::Test ucc-window-activation)
    if(UCC_READ_ONLY_PREVIEW)
      add_test(
        NAME test_gui_regressions
        COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- ${BASH_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/run_gui_audit_test.sh $<TARGET_FILE:test_gui_regressions>
          n12_mainwindow_ctor_avoids_sync_dbus_capability_calls
          n13_keyboard_visualizer_avoids_blocking_detect_layout_in_ctor
          n26_preview_mode_allows_readonly_webcam_sw_available
          n31_fan_control_tab_disables_remove_for_builtin_profile
          n28_sysfs_node_is_available_does_not_terminate_on_eacces
          p0_14_monitor_tab_sticky_mark_click_no_sync_self_delete_uaf
          p0_15_hardware_tab_accepts_null_parent_without_crash
          m_gui_05_read_json_int_preserves_negative_gpu_clock_offsets
      )
    else()
      add_test(
        NAME test_gui_regressions
        COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- ${BASH_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/run_gui_audit_test.sh $<TARGET_FILE:test_gui_regressions>
      )
    endif()
  endif()

  add_executable(test_gui_instance test_gui_instance.cpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/GuiInstance.cpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/inc/GuiInstance.hpp)
  add_dependencies(test_gui_instance ucc-gui)
  if(UCC_PACKAGE_RUST_RUNTIME)
    target_compile_definitions(test_gui_instance PRIVATE UCC_PACKAGE_RUST_RUNTIME)
  endif()
  target_include_directories(test_gui_instance PRIVATE ${CMAKE_SOURCE_DIR}/ucc-gui/inc)
  target_link_libraries(test_gui_instance PRIVATE Qt6::Widgets Qt6::DBus Qt6::Test ucc-window-activation)
  add_test(NAME test_gui_instance COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- $<TARGET_FILE:test_gui_instance>)
  set_tests_properties(test_gui_instance PROPERTIES ENVIRONMENT "QT_QPA_PLATFORM=offscreen")

  if(TARGET ucc-desktop-support AND NOT UCC_READ_ONLY_PREVIEW)
    add_executable(test_gui_rust_e2e test_gui_rust_e2e.cpp)
    target_include_directories(test_gui_rust_e2e PRIVATE ${CMAKE_SOURCE_DIR}/ucc-gui/inc ${CMAKE_SOURCE_DIR}/include ${CMAKE_SOURCE_DIR}/libucc-dbus)
    target_link_libraries(test_gui_rust_e2e PRIVATE ucc_gui_test_objects ucc-desktop-support ucc-dbus Qt6::Widgets Qt6::Charts Qt6::Test ucc-window-activation)
    add_test(
      NAME test_gui_rust_e2e
      COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- ${BASH_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/run_rust_interop_test.sh $<TARGET_FILE:test_gui_rust_e2e> ${CMAKE_SOURCE_DIR}
    )
  endif()

  if(NOT UCC_READ_ONLY_PREVIEW)
    add_executable(test_system_monitor test_system_monitor.cpp
      ${CMAKE_SOURCE_DIR}/ucc-gui/src/SystemMonitor.cpp
      ${CMAKE_SOURCE_DIR}/ucc-gui/inc/SystemMonitor.hpp)
    add_dependencies(test_system_monitor ucc-gui)
    target_include_directories(test_system_monitor PRIVATE ${CMAKE_SOURCE_DIR}/ucc-gui/inc ${CMAKE_SOURCE_DIR}/include)
    target_link_libraries(test_system_monitor PRIVATE ucc-dbus Qt6::Core Qt6::Test)
    add_test(NAME test_system_monitor COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- ${BASH_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/run_private_system_bus.sh $<TARGET_FILE:test_system_monitor>)
  endif()
elseif(BUILD_GUI)
  message(${_UCC_MISSING_TEST_DEP_LEVEL} "Skipping Qt6 GUI D-Bus tests: dbus-run-session not found")
endif()

if(BUILD_GUI)
  find_package(Qt6 REQUIRED COMPONENTS Widgets)
  add_executable(test_fan_curve_editor test_fan_curve_editor.cpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/src/FanCurveEditorWidget.cpp
    ${CMAKE_SOURCE_DIR}/ucc-gui/inc/FanCurveEditorWidget.hpp)
  target_include_directories(test_fan_curve_editor PRIVATE ${CMAKE_SOURCE_DIR}/ucc-gui/inc)
  target_link_libraries(test_fan_curve_editor PRIVATE Qt6::Widgets Qt6::Test)
  add_test(NAME test_fan_curve_editor COMMAND test_fan_curve_editor)
  set_tests_properties(test_fan_curve_editor PROPERTIES ENVIRONMENT "QT_QPA_PLATFORM=offscreen")

  ucc_add_test(test_app_logging test_app_logging.cpp)
  target_sources(test_app_logging PRIVATE ${CMAKE_SOURCE_DIR}/ucc-gui/src/AppLogging.cpp)
  target_include_directories(test_app_logging PRIVATE ${CMAKE_SOURCE_DIR}/ucc-gui/inc ${CMAKE_SOURCE_DIR}/libucc-dbus)
  if(TARGET ucc-gui AND CMAKE_SYSTEM_NAME STREQUAL "Linux")
    add_test(
      NAME test_gui_ldd_invariants
      COMMAND ${BASH_EXECUTABLE} ${CMAKE_SOURCE_DIR}/scripts/check_gui_ldd.sh $<TARGET_FILE:ucc-gui>
    )
  endif()
endif()

if(TARGET ucc-dbus AND DBUS_RUN_SESSION_EXECUTABLE)
  if(NOT UCC_READ_ONLY_PREVIEW)
    add_executable(test_rust_uccd_interop test_rust_uccd_interop.cpp)
    target_link_libraries(test_rust_uccd_interop PRIVATE ucc-dbus Qt6::Core Qt6::DBus Qt6::Test)
    add_test(
      NAME test_rust_uccd_interop
      COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- ${BASH_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/run_rust_interop_test.sh $<TARGET_FILE:test_rust_uccd_interop> ${CMAKE_SOURCE_DIR}
    )
  endif()
elseif(TARGET ucc-dbus)
  message(${_UCC_MISSING_TEST_DEP_LEVEL} "Skipping test_rust_uccd_interop: dbus-run-session not found")
endif()
