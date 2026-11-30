// SPDX-License-Identifier: GPL-3.0-or-later

#include <QtTest/QtTest>
#include <QApplication>
#include <QCheckBox>
#include <QComboBox>
#include <QDBusInterface>
#include <QElapsedTimer>
#include <QFrame>
#include <QLabel>
#include <QPointer>
#include <QPushButton>
#include <QSignalSpy>
#include <QSpinBox>
#include <QTabWidget>
#include <QTableWidget>
#include <QThread>
#include <QTimer>
#include <QVBoxLayout>

#include "BatterySettingsWidget.hpp"
#include "DashboardTab.hpp"
#include "DetectLayout.hpp"
#include "FanControlTab.hpp"
#include "FluentTheme.hpp"
#include "KeyboardVisualizerWidget.hpp"
#include "MainWindow.hpp"
#include "MonitorTab.hpp"
#include "NotificationCenter.hpp"
#include "PowerDevicesTab.hpp"
#include "ProfileManager.hpp"
#include "SystemMonitor.hpp"
#include "UccdClient.hpp"

using namespace ucc;

class TestGuiMemoryLifetime : public QObject
{
  Q_OBJECT

private slots:
  void testNoDoubleOwnership()
  {
    {
      SystemMonitor monitor( nullptr );
      QVERIFY( monitor.findChildren< UccdClient * >().isEmpty() );
    }
    {
      ProfileManager pm( nullptr );
      QVERIFY( pm.findChildren< UccdClient * >().isEmpty() );
    }
{
      UccdClient sharedClient;
      {
        ProfileManager pm( &sharedClient );
        SystemMonitor monitor( &sharedClient );
        QVERIFY( pm.findChildren< UccdClient * >().isEmpty() );
        QVERIFY( monitor.findChildren< UccdClient * >().isEmpty() );
      }
      // sharedClient must still be alive and valid after pm & monitor destruction.
      QVERIFY( sharedClient.parent() == nullptr );
    }
    {
      // MainWindow must destroy centralWidget (child tabs) before its unique_ptr services.
      MainWindow win;
      QCoreApplication::processEvents();
    }
  }

  void testNullClientGuards()
  {
    {
      BatterySettingsWidget widget( nullptr );
      widget.reload();
      QCoreApplication::processEvents();
    }
    {
      PowerDevicesTab tab( nullptr );
      auto *status = tab.findChild< QLabel * >( QStringLiteral( "powerDevicesStatus" ) );
      QVERIFY( status != nullptr );
      QCOMPARE( status->text(), QStringLiteral( "Service unavailable" ) );

      // Populate a table row with missing/non-standard cell widgets and verify collect() does not crash.
      auto *table = tab.findChild< QTableWidget * >( QStringLiteral( "powerDeviceTable" ) );
      QVERIFY( table != nullptr );
      table->setRowCount( 1 );
      table->setCellWidget( 0, 1, nullptr );
      table->setCellWidget( 0, 2, new QLabel( QStringLiteral( "unexpected" ) ) );
      auto *spin = new QSpinBox();
      spin->setValue( 42 );
      table->setCellWidget( 0, 3, spin );
      // Invoke collect() directly with null and non-combo/spin cell widgets.
      const QJsonObject collected = tab.collect();
      QVERIFY( collected.contains( QStringLiteral( "devices" ) ) );
      QVERIFY( collected.contains( QStringLiteral( "cpu" ) ) );
      QCoreApplication::processEvents();
    }
    {
      MonitorTab tab( nullptr );
      auto *status = tab.findChild< QLabel * >( QStringLiteral( "monitorStatus" ) );
      QVERIFY( status != nullptr );
      QCOMPARE( status->text(), QStringLiteral( "Waiting for service" ) );
    }
  }

  void testNotificationCenterNullAndNarrowing()
  {
    {
      // Null bell button must not crash.
      NotificationCenter center( nullptr, nullptr );
      center.addEvent( QStringLiteral( "System" ), QStringLiteral( "Test event 1" ) );
      center.addEvent( QStringLiteral( "System" ), QStringLiteral( "Test event 2" ) );
      QCOMPARE( center.unreadCount(), 2 );
      center.markAllRead();
      QCOMPARE( center.unreadCount(), 0 );
      center.clearAll();
      QCOMPARE( center.unreadCount(), 0 );
      center.hide();
    }
    {
      // Unshown bell button in offscreen mode: openPanel() falls back safely to primaryScreen().
      QPushButton bell;
      NotificationCenter center( &bell, nullptr );
      center.addEvent( QStringLiteral( "Cooling" ), QStringLiteral( "Fan profile updated" ) );
      QCOMPARE( center.unreadCount(), 1 );
      bell.click();
      QVERIFY( center.isVisible() );
      center.hide();
    }
    {
      // Destroying bell before NotificationCenter must not leave a dangling pointer.
      auto bell = std::make_unique< QPushButton >();
      NotificationCenter center( bell.get(), nullptr );
      bell.reset();
      center.addEvent( QStringLiteral( "Power" ), QStringLiteral( "After bell destroyed" ) );
      QCOMPARE( center.unreadCount(), 1 );
      center.markAllRead();
      QCOMPARE( center.unreadCount(), 0 );
    }
  }

  void testKeyboardVisualizerThreadShutdown()
  {
    const QByteArray savedXkb = qgetenv( "XKB_DEFAULT_LAYOUT" );
    qunsetenv( "XKB_DEFAULT_LAYOUT" );

    // Repeatedly construct and immediately destroy non-calibrated widgets while background
    // layout detection is active; must not trigger SIGABRT or hang.
    for ( int i = 0; i < 4; ++i )
    {
      auto widget = std::make_unique< KeyboardVisualizerWidget >( 126, 255, nullptr, false );
      QCoreApplication::processEvents();
    }

    // Verify detectKeyboardLayout() exits promptly when thread interruption is requested.
    QElapsedTimer elapsed;
    elapsed.start();
    QString result;
    QThread *worker = QThread::create( [&result]() {
      QThread::currentThread()->requestInterruption();
      result = detectKeyboardLayout();
    } );
    worker->start();
    QVERIFY( worker->wait( 1000 ) );
    delete worker;
    QVERIFY( elapsed.elapsed() < 500 );
    QVERIFY( result.isEmpty() );

    if ( !savedXkb.isNull() )
      qputenv( "XKB_DEFAULT_LAYOUT", savedXkb );
  }

  void testCardVisibilityChildAdded()
  {
    QWidget host;
    auto *hostLayout = new QVBoxLayout( &host );
    QFrame *card = FluentTheme::createCard( &host );
    auto *cardLayout = new QVBoxLayout( card );
    hostLayout->addWidget( card );

    FluentTheme::collapseWhenEmpty( card );
    QCoreApplication::processEvents();
    QVERIFY( card->isHidden() );

    // Dynamically add a child widget AFTER collapseWhenEmpty(card) was called.
    auto *dynamicLabel = new QLabel( QStringLiteral( "Dynamic content" ), card );
    cardLayout->addWidget( dynamicLabel );
    QCoreApplication::processEvents();
    QVERIFY( !card->isHidden() );

    // Hiding the dynamically added child must collapse the card again.
    dynamicLabel->hide();
    QCoreApplication::processEvents();
    QVERIFY( card->isHidden() );

    // Showing it again must expand the card.
    dynamicLabel->show();
    QCoreApplication::processEvents();
    QVERIFY( !card->isHidden() );
  }

  void testThemeTokensAndDriverHealthBanner()
  {
    FluentTheme::apply( *qApp );
    FluentTheme::setMode( FluentTheme::Mode::Light, false );
    const QString lightSheet = qApp->styleSheet();
    QVERIFY( lightSheet.contains( QStringLiteral( "QLabel#driverHealthBanner" ) ) );
    QVERIFY( lightSheet.contains( QStringLiteral( "#fde7e9" ), Qt::CaseInsensitive ) );

    FluentTheme::setMode( FluentTheme::Mode::Dark, false );
    const QString darkSheet = qApp->styleSheet();
    QVERIFY( darkSheet.contains( QStringLiteral( "QLabel#driverHealthBanner" ) ) );
    QVERIFY( darkSheet.contains( QStringLiteral( "#511f26" ), Qt::CaseInsensitive ) );

    UccdClient client;
    ProfileManager pm( &client );
    SystemMonitor monitor( &client );
    DashboardTab dashboard( &monitor, &pm, false );
    auto *banner = dashboard.findChild< QLabel * >( QStringLiteral( "driverHealthBanner" ) );
    QVERIFY( banner != nullptr );
    QVERIFY( banner->styleSheet().isEmpty() );
  }

  void testFanControlTabWaterCoolerSupportAndPolling()
  {
    ProfileManager pm( nullptr );
    // Start with waterCoolerSupported = false; sub-tab must still exist and be hidden.
    FanControlTab tab( nullptr, &pm, false );

    auto *subTabs = tab.findChild< QTabWidget * >( QStringLiteral( "coolingPages" ) );
    QVERIFY( subTabs != nullptr );
    QCOMPARE( subTabs->count(), 2 );
    QVERIFY( !subTabs->isTabVisible( 1 ) );

    auto timers = tab.findChildren< QTimer * >( QString(), Qt::FindDirectChildrenOnly );
    QVERIFY( !timers.isEmpty() );
    QTimer *pollTimer = timers.first();
    QVERIFY( !pollTimer->isActive() );

    // Enable support -> sub-tab becomes visible.
    tab.setWaterCoolerSupported( true );
    QVERIFY( subTabs->isTabVisible( 1 ) );

    // Toggle water cooler checkbox ON while hidden -> polling stays paused until shown.
    auto *enableCheck = tab.findChild< QCheckBox * >();
    QVERIFY( enableCheck != nullptr );
    enableCheck->setChecked( true );
    QVERIFY( !pollTimer->isActive() );

    // Showing the tab starts polling; hiding stops it.
    tab.show();
    QVERIFY( pollTimer->isActive() );
    tab.hide();
    QVERIFY( !pollTimer->isActive() );
    tab.show();
    QVERIFY( pollTimer->isActive() );

    // Disable support while checkbox is still checked -> tab hidden AND timer stopped.
    tab.setWaterCoolerSupported( false );
    QVERIFY( !subTabs->isTabVisible( 1 ) );
    QVERIFY( !pollTimer->isActive() );
  }
};

int main( int argc, char *argv[] )
{
  // 1. Before any QApplication exists, FluentTheme::events() must safely return nullptr.
  if ( FluentTheme::events() != nullptr )
  {
    qCritical( "Expected FluentTheme::events() to return nullptr when qApp is null" );
    return 1;
  }

  // 2. Verify ThemeEvents QPointer survives QApplication destruction and recreation.
  QPointer< FluentTheme::ThemeEvents > firstEvents;
  {
    QApplication firstApp( argc, argv );
    firstEvents = FluentTheme::events();
    if ( !firstEvents )
    {
      qCritical( "Expected FluentTheme::events() to be non-null with active QApplication" );
      return 1;
    }
    QSignalSpy spy( firstEvents, &FluentTheme::ThemeEvents::changed );
    FluentTheme::setMode( FluentTheme::Mode::Dark, false );
    if ( spy.count() != 1 )
    {
      qCritical( "Expected ThemeEvents::changed signal to fire on first QApplication" );
      return 1;
    }
  }
  if ( !firstEvents.isNull() )
  {
    qCritical( "Expected first ThemeEvents to be destroyed with first QApplication" );
    return 1;
  }
  if ( FluentTheme::events() != nullptr )
  {
    qCritical( "Expected FluentTheme::events() to return nullptr after QApplication destruction" );
    return 1;
  }

  // 3. Create a fresh QApplication and verify ThemeEvents is safely recreated, then run QTest suite.
  QApplication app( argc, argv );
  FluentTheme::ThemeEvents *secondEvents = FluentTheme::events();
  if ( !secondEvents )
  {
    qCritical( "Expected FluentTheme::events() to be recreated on second QApplication" );
    return 1;
  }
  {
    QSignalSpy spy( secondEvents, &FluentTheme::ThemeEvents::changed );
    FluentTheme::setMode( FluentTheme::Mode::Light, false );
    if ( spy.count() != 1 )
    {
      qCritical( "Expected ThemeEvents::changed signal to fire on second QApplication" );
      return 1;
    }
  }

  TestGuiMemoryLifetime tc;
  return QTest::qExec( &tc, argc, argv );
}

#include "test_gui_memory_lifetime.moc"
