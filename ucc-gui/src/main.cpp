// SPDX-License-Identifier: GPL-3.0-or-later
/*
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

#include <QApplication>
#include <QCoreApplication>
#include <QMessageBox>
#include <QTextStream>
#include <QScopeGuard>
#include <QTimer>
#include <algorithm>
#include <cerrno>
#include <cstdlib>
#include <cstring>
#include <limits>
#include "MainWindow.hpp"
#include "PreviewMode.hpp"
#include "FluentTheme.hpp"
#include "GuiInstance.hpp"
#include "DesktopPreferences.hpp"
#include <QDBusConnectionInterface>
#include "AppLogging.hpp"
#include "SystemMonitor.hpp"
#include "UccdClient.hpp"
#include "version.h"

int main( int argc, char *argv[] )
{
  int displayCount = 0;
  for ( int i = 1; i < argc; ++i )
  {
    if ( std::strcmp( argv[i], "--version" ) == 0 || std::strcmp( argv[i], "-v" ) == 0 )
    {
      QTextStream( stdout ) << "ucc-gui " << UCC_VERSION_FULL << Qt::endl;
      return 0;
    }
    if ( std::strcmp( argv[i], "--help" ) == 0 || std::strcmp( argv[i], "-h" ) == 0 )
    {
      QTextStream( stdout )
          << "Usage: ucc-gui [options]\n"
          << "Options:\n"
          << "  -h, --help                   Show this help message and exit\n"
          << "  -v, --version                Show version information and exit\n"
          << "  --display N                  Print N telemetry samples and exit\n"
          << "  --show                       Show the main window on startup\n"
          << "  --minimized                  Start minimized to tray\n"
          << "  --import-preferences FILE    Import desktop preferences from FILE\n"
          << "  --preferences-only           Exit after importing preferences\n";
      return 0;
    }
    if ( std::strcmp( argv[i], "--display" ) == 0 && i + 1 < argc )
    {
      errno = 0;
      char *end = nullptr;
      const long parsed = std::strtol( argv[i + 1], &end, 10 );
      if ( end != argv[i + 1] && *end == '\0' && errno != ERANGE && parsed > 0 )
        displayCount = static_cast< int >( std::min< long >( parsed, std::numeric_limits< int >::max() ) );
      break;
    }
  }

  if ( displayCount > 0 )
  {
    QCoreApplication app( argc, argv );
    app.setOrganizationName( "UniwillControlCenter" );
    app.setOrganizationDomain( "uniwill.local" );
    app.setApplicationName( "ucc-gui" );
    app.setApplicationVersion( UCC_VERSION_FULL );

    ucc::SystemMonitor monitor;
    QTextStream out( stdout );

    QTimer watchdog;
    watchdog.setSingleShot(true);
    watchdog.setInterval(4000);
    QObject::connect(&watchdog, &QTimer::timeout, &app, [&app] {
      QTextStream(stderr) << "Timed out waiting for UCC metrics" << Qt::endl;
      app.exit(2);
    });
    int received = 0;
    QObject::connect(&monitor, &ucc::SystemMonitor::metricsUpdated, &app, [&] {
      out << "cpu_temp=" << monitor.cpuTemp()
          << " cpu_freq=" << monitor.cpuFrequency()
          << " cpu_power=" << monitor.cpuPower()
          << " cpu_fan=" << monitor.cpuFanSpeed()
          << " gpu_temp=" << monitor.gpuTemp()
          << " gpu_freq=" << monitor.gpuFrequency()
          << " gpu_power=" << monitor.gpuPower()
          << " gpu_fan=" << monitor.gpuFanSpeed() << Qt::endl;
      if (++received >= displayCount) app.quit();
      else watchdog.start();
    });
    monitor.setMonitoringActive(true);
    watchdog.start();
    monitor.refreshAll();
    return app.exec();
  }

  QApplication app( argc, argv );
  app.setApplicationDisplayName("ucc-rusted");
  app.setDesktopFileName("ucc-gui");
  app.setOrganizationName( "UniwillControlCenter" );
  app.setOrganizationDomain( "uniwill.local" );
  app.setApplicationName( "ucc-gui" );
  app.setApplicationVersion( UCC_VERSION_FULL );

  const auto arguments=app.arguments();
  const int importAt=arguments.indexOf("--import-preferences");
  if(importAt>=0) {
    if(importAt+1>=arguments.size()) {QTextStream(stderr)<<"--import-preferences requires FILE"<<Qt::endl;return 1;}
    QString error;
    if(!ucc::importDesktopPreferences(arguments.value(importAt+1),error)) {QTextStream(stderr)<<"Preference import failed: "<<error<<Qt::endl;return 1;}
    if(arguments.contains("--preferences-only")) return 0;
  } else if(arguments.contains("--preferences-only")) {QTextStream(stderr)<<"--preferences-only requires --import-preferences FILE"<<Qt::endl;return 1;}

  const bool showRequested = arguments.contains("--show");
  const bool minimizedRequested = !showRequested && arguments.contains("--minimized");
#ifdef UCC_PACKAGE_RUST_RUNTIME
  if (minimizedRequested)
    return 0;
  const bool startMinimized = !showRequested && ucc::startMinimizedPreference();
#else
  const bool startMinimized = minimizedRequested ||
      (!showRequested && ucc::startMinimizedPreference());
#endif

  ucc::GuiInstance instance;
  const auto instanceResult = instance.startOrActivate(startMinimized);
  if (instanceResult != ucc::GuiInstance::Result::Primary)
    return instanceResult == ucc::GuiInstance::Result::ActivatedExisting ? 0 : 1;

  ucc::AppLogging::initialize();
  const auto loggingGuard = qScopeGuard([] { ucc::AppLogging::shutdown(); });
  QObject::connect(&app,&QCoreApplication::aboutToQuit,&app,[] {ucc::AppLogging::shutdown();});
  ucc::FluentTheme::apply(app);

  // ensure window decorations and the application use the theme icon we installed
  app.setWindowIcon( QIcon::fromTheme( "ucc-gui" ) );

  if ( !ucc::readOnlyPreview )
  {
    ucc::UccdClient client;
    for (;;)
    {
      QString detail;
      const auto status = client.checkDeviceSupport( &detail );
      if ( status == ucc::DeviceSupportStatus::Supported )
        break;
      if ( status == ucc::DeviceSupportStatus::Unsupported )
      {
        QMessageBox box(
          QMessageBox::Critical,
          QStringLiteral( "Unsupported Device" ),
          QStringLiteral(
            "This laptop model is not supported by UCC.\n\n"
            "Running UCC on untested hardware may cause\n"
            "unexpected behavior, even damage." ) );
        box.setTextFormat( Qt::PlainText );
        if ( !detail.isEmpty() )
          box.setInformativeText( detail );
        auto *retryBtn = box.addButton( QMessageBox::Retry );
        box.addButton( QMessageBox::Close );
        box.setDefaultButton( retryBtn );
        box.exec();
        if ( box.clickedButton() != retryBtn )
          return 1;
        continue;
      }
      const QString title = ( status == ucc::DeviceSupportStatus::Timeout )
        ? QStringLiteral( "UCC Daemon Timed Out" )
        : QStringLiteral( "UCC Daemon Unavailable" );
      const QString text = ( status == ucc::DeviceSupportStatus::Timeout )
        ? QStringLiteral( "Timed out waiting for uccd while checking device support." )
        : QStringLiteral( "Could not connect to the uccd background service (com.uniwill.uccd)." );
      QMessageBox box( QMessageBox::Warning, title, text );
      box.setTextFormat( Qt::PlainText );
      box.setInformativeText( detail.isEmpty()
        ? QStringLiteral( "Start or inspect uccd.service and choose Retry." )
        : detail );
      auto *retryBtn = box.addButton( QMessageBox::Retry );
      box.addButton( QMessageBox::Close );
      box.setDefaultButton( retryBtn );
      box.exec();
      if ( box.clickedButton() != retryBtn )
        return 1;
    }
  }

  ucc::MainWindow window;
  if (startMinimized) {
    auto *bus = QDBusConnection::sessionBus().interface();
    const QString trayService = ucc::readOnlyPreview
        ? QStringLiteral("com.uniwill.UccDesktopTrayPreview")
        : QStringLiteral("com.uniwill.UccDesktopTray");
    if (bus && bus->isServiceRegistered(trayService).value()) {
      window.show();
      app.processEvents();
      window.hide();
    } else {
      window.showMinimized();
    }
  } else {
    window.show();
  }
  instance.setWindow(&window);

  return app.exec();
}
