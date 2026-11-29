# SPDX-License-Identifier: GPL-3.0-or-later

cmake_minimum_required( VERSION 3.20 )

project( ucc-gui
  VERSION ${CMAKE_PROJECT_VERSION}
  DESCRIPTION "Uniwill Control Center GUI application"
  LANGUAGES CXX
)

set( CMAKE_CXX_STANDARD 20 )
set( CMAKE_CXX_STANDARD_REQUIRED ON )
set( CMAKE_CXX_EXTENSIONS OFF )

set( CMAKE_AUTOMOC ON )
set( CMAKE_AUTORCC ON )

# Find Qt6
find_package( Qt6 REQUIRED COMPONENTS
  Core
  Gui
  Widgets
  DBus
  Charts
)

# Application sources
set( UCC_GUI_SOURCES
  inc/CpuCoreSelectionWidget.hpp
  resources/fluent.qrc
  resources/legal.qrc
  src/AboutPage.cpp
  inc/AboutPage.hpp
  src/AppLogging.cpp
  inc/AppLogging.hpp
  src/NotificationCenter.cpp
  inc/NotificationCenter.hpp
  src/FluentEntrance.cpp
  inc/FluentEntrance.hpp
  src/FluentSidebar.cpp
  inc/FluentSidebar.hpp
  src/FluentTheme.cpp
  inc/FluentTheme.hpp
  src/main.cpp
  src/GuiInstance.cpp
  inc/GuiInstance.hpp
  src/MainWindow.cpp
  inc/MainWindow.hpp
  src/FanControlTab.cpp
  inc/FanControlTab.hpp
  src/DashboardTab.cpp
  inc/DashboardTab.hpp
  src/HardwareTab.cpp
  inc/HardwareTab.hpp
  src/PowerDevicesTab.cpp
  inc/PowerDevicesTab.hpp
  src/LightbarTab.cpp
  inc/LightbarTab.hpp
  src/KeyboardTab.cpp
  src/ProfileManager.cpp
  inc/ProfileManager.hpp
  src/SystemMonitor.cpp
  inc/SystemMonitor.hpp
  src/FanCurveEditorWidget.cpp
  inc/FanCurveEditorWidget.hpp
  src/PumpCurveEditorWidget.cpp
  inc/PumpCurveEditorWidget.hpp
  src/KeyboardVisualizerWidget.cpp
  inc/KeyboardVisualizerWidget.hpp
  src/DetectLayout.cpp
  inc/DetectLayout.hpp
  src/AssignKeyZones.cpp
  inc/AssignKeyZones.hpp
  src/MonitorTab.cpp
  inc/MonitorTab.hpp
)

set( UCC_GUI_LIBRARIES
  ucc-desktop-support
  ucc-window-activation
  Qt6::Core
  Qt6::Gui
  Qt6::Widgets
  Qt6::DBus
  Qt6::Charts
  ucc-dbus
)

add_executable( ucc-gui
  ${UCC_GUI_SOURCES}
)

target_include_directories( ucc-gui PRIVATE
  inc/
)

target_link_libraries( ucc-gui PRIVATE
  ${UCC_GUI_LIBRARIES}
)

if( TARGET PkgConfig::UCC_XCB )
  target_link_libraries( ucc-gui PRIVATE PkgConfig::UCC_XCB )
  target_compile_definitions( ucc-gui PRIVATE UCC_HAS_X11_BLUR )
endif()

if( UCC_PACKAGE_RUST_RUNTIME )
  target_compile_definitions( ucc-gui PRIVATE UCC_PACKAGE_RUST_RUNTIME=1 )
endif()

# Installation
install( TARGETS ucc-gui
  RUNTIME DESTINATION bin
)

# Install desktop file so packaging systems and desktop environments pick it up
install( FILES ucc-gui.desktop DESTINATION share/applications )

# Custom run target
add_custom_target( run
  COMMAND $<TARGET_FILE:ucc-gui>
  DEPENDS ucc-gui
  COMMENT "Running UCC GUI application..."
)

if( BUILD_TESTS )
  find_package( Qt6 REQUIRED COMPONENTS Test )
  enable_testing()
  find_program( DBUS_RUN_SESSION_EXECUTABLE dbus-run-session )

  function( ucc_gui_add_isolated_test target_name )
    if( DBUS_RUN_SESSION_EXECUTABLE )
      add_test( NAME ${target_name}
        COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- bash ${CMAKE_SOURCE_DIR}/tests/run_gui_audit_test.sh $<TARGET_FILE:${target_name}>
      )
    else()
      add_test( NAME ${target_name} COMMAND $<TARGET_FILE:${target_name}> )
      set_tests_properties( ${target_name} PROPERTIES
        ENVIRONMENT "QT_QPA_PLATFORM=offscreen;DBUS_SYSTEM_BUS_ADDRESS=unix:path=/nonexistent/ucc-test-system-bus;DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent/ucc-test-session-bus"
      )
    endif()
  endfunction()

  set( UCC_GUI_TEST_SOURCES ${UCC_GUI_SOURCES} )
  list( REMOVE_ITEM UCC_GUI_TEST_SOURCES src/main.cpp )
  list( APPEND UCC_GUI_TEST_SOURCES tests/test_gui_memory_lifetime.cpp )
  add_executable( test_gui_memory_lifetime ${UCC_GUI_TEST_SOURCES} )
  target_include_directories( test_gui_memory_lifetime PRIVATE
    inc/
  )
  target_link_libraries( test_gui_memory_lifetime PRIVATE
    ${UCC_GUI_LIBRARIES}
    Qt6::Test
  )
  ucc_gui_add_isolated_test( test_gui_memory_lifetime )

  add_executable( test_v1_gui_features
    tests/test_v1_gui_features.cpp
    src/SystemMonitor.cpp
    inc/SystemMonitor.hpp
    src/DashboardTab.cpp
    inc/DashboardTab.hpp
    src/HardwareTab.cpp
    inc/HardwareTab.hpp
    src/ProfileManager.cpp
    inc/ProfileManager.hpp
    src/FluentTheme.cpp
    inc/FluentTheme.hpp
    inc/FluentToggle.hpp
    resources/fluent.qrc
  )
  target_include_directories( test_v1_gui_features PRIVATE
    inc/
  )
  target_link_libraries( test_v1_gui_features PRIVATE
    ucc-desktop-support
    ucc-dbus
    Qt6::Core
    Qt6::Gui
    Qt6::Widgets
    Qt6::DBus
    Qt6::Test
  )
  ucc_gui_add_isolated_test( test_v1_gui_features )
endif()
