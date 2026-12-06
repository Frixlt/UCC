# SPDX-License-Identifier: GPL-3.0-or-later

cmake_minimum_required( VERSION 3.20 )

set( _ucc_dbus_ver "${CMAKE_PROJECT_VERSION}" )
if( NOT _ucc_dbus_ver )
  set( _ucc_dbus_ver "1.1.3" )
endif()

project( libucc-dbus
  VERSION ${_ucc_dbus_ver}
  DESCRIPTION "DBus client library for uccd daemon"
  LANGUAGES CXX
)

set( CMAKE_CXX_STANDARD 20 )
set( CMAKE_CXX_STANDARD_REQUIRED ON )
set( CMAKE_CXX_EXTENSIONS OFF )

# Find dependencies
find_package( Qt6 REQUIRED COMPONENTS Core DBus )

# Library sources
add_library( ucc-dbus STATIC
  UccdClient.cpp
)
set_target_properties( ucc-dbus PROPERTIES
  POSITION_INDEPENDENT_CODE ON
  AUTOMOC ON
)
if(UCC_READ_ONLY_PREVIEW)
  target_compile_definitions(ucc-dbus PUBLIC UCC_READ_ONLY_PREVIEW)
  # A preview must never resolve the installed write-enabled client library.
  set_target_properties(ucc-dbus PROPERTIES OUTPUT_NAME ucc-dbus-preview)
endif()

target_include_directories( ucc-dbus
  PUBLIC
    $<BUILD_INTERFACE:${CMAKE_CURRENT_SOURCE_DIR}>
)

target_link_libraries( ucc-dbus
  PUBLIC
    Qt6::Core
    Qt6::DBus
)

if( CMAKE_SOURCE_DIR STREQUAL CMAKE_CURRENT_SOURCE_DIR )
  target_compile_options( ucc-dbus PRIVATE -Wall -Wextra -Wpedantic )
endif()

# Internal helper library linked statically into clients (ADR-01).

if( BUILD_TESTS )
  enable_testing()
  find_package( Qt6 REQUIRED COMPONENTS Test )
  add_executable( test_libucc_dbus_async
    tests/test_async_dbus.cpp
  )
  set_target_properties( test_libucc_dbus_async PROPERTIES AUTOMOC ON )
  target_link_libraries( test_libucc_dbus_async PRIVATE
    ucc-dbus
    Qt6::Core
    Qt6::DBus
    Qt6::Test
  )
  if( CMAKE_SOURCE_DIR STREQUAL CMAKE_CURRENT_SOURCE_DIR )
    target_compile_options( test_libucc_dbus_async PRIVATE -Wall -Wextra -Wpedantic )
  endif()
  find_program( DBUS_RUN_SESSION_EXECUTABLE dbus-run-session )
  if( DBUS_RUN_SESSION_EXECUTABLE )
    add_test(
      NAME libucc_dbus_async
      COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} --
        /bin/sh -c [=[DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS" exec "$1"]=] _ $<TARGET_FILE:test_libucc_dbus_async>
    )
  else()
    add_test( NAME libucc_dbus_async COMMAND test_libucc_dbus_async )
    set_tests_properties( libucc_dbus_async PROPERTIES
      ENVIRONMENT "DBUS_SYSTEM_BUS_ADDRESS=unix:path=/nonexistent/ucc-test-system-bus"
    )
  endif()
endif()
