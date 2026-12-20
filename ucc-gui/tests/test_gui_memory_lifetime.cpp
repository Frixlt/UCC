// SPDX-License-Identifier: GPL-3.0-or-later

#include <limits>
#include <memory>
#include <QScopeGuard>
#include <QtTest/QtTest>
#include <QApplication>
#include <QCheckBox>
#include <QComboBox>
#include <QDBusInterface>
#include <QElapsedTimer>
#include <QFrame>
#include <QJsonArray>
#include <QJsonObject>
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
#include "FanCurveEditorWidget.hpp"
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
    auto restoreXkb = qScopeGuard( [savedXkb]() {
      if ( !savedXkb.isNull() )
        qputenv( "XKB_DEFAULT_LAYOUT", savedXkb );
      else
        qunsetenv( "XKB_DEFAULT_LAYOUT" );
    } );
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
    auto result = std::make_shared< QString >();
    QThread *worker = QThread::create( [result]() {
      QThread::currentThread()->requestInterruption();
      *result = detectKeyboardLayout();
    } );
    auto cleanupWorker = qScopeGuard( [&worker]() {
      if ( worker )
      {
        worker->requestInterruption();
        worker->wait();
        delete worker;
        worker = nullptr;
      }
    } );
    worker->start();
    const bool finished = worker->wait( 2000 );
    QVERIFY( finished );
    QVERIFY( elapsed.elapsed() < 2000 );
    QVERIFY( result->isEmpty() );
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

    // Showing the tab on sub-tab 0 ("System (CPU / GPU)") keeps water-cooler polling paused;
    // switching to sub-tab 1 ("Water Cooler") starts polling, and hiding or switching back stops it.
    tab.show();
    QVERIFY( !pollTimer->isActive() );
    subTabs->setCurrentIndex( 1 );
    QVERIFY( pollTimer->isActive() );
    tab.hide();
    QVERIFY( !pollTimer->isActive() );
    tab.show();
    QVERIFY( pollTimer->isActive() );
    subTabs->setCurrentIndex( 0 );
    QVERIFY( !pollTimer->isActive() );
    subTabs->setCurrentIndex( 1 );
    QVERIFY( pollTimer->isActive() );

    // Disable support while checkbox is still checked -> tab hidden AND timer stopped.
    tab.setWaterCoolerSupported( false );
    QVERIFY( !subTabs->isTabVisible( 1 ) );
    QVERIFY( !pollTimer->isActive() );
  }

  void testFanCurveEditorMinNonZeroDuty()
  {
    // Pure snapping math: 0% stays 0%, (0, 12.5%) snaps to 0% (zero-RPM), [12.5%, 25%) snaps to 25%, >=25% unchanged.
    QCOMPARE( FanCurveEditorWidget::snapDutyToMinNonZero( 0.0, 25.0 ), 0.0 );
    QCOMPARE( FanCurveEditorWidget::snapDutyToMinNonZero( 1.0, 25.0 ), 0.0 );
    QCOMPARE( FanCurveEditorWidget::snapDutyToMinNonZero( 12.0, 25.0 ), 0.0 );
    QCOMPARE( FanCurveEditorWidget::snapDutyToMinNonZero( 13.0, 25.0 ), 25.0 );
    QCOMPARE( FanCurveEditorWidget::snapDutyToMinNonZero( 20.0, 25.0 ), 25.0 );
    QCOMPARE( FanCurveEditorWidget::snapDutyToMinNonZero( 24.0, 25.0 ), 25.0 );
    QCOMPARE( FanCurveEditorWidget::snapDutyToMinNonZero( 25.0, 25.0 ), 25.0 );
    QCOMPARE( FanCurveEditorWidget::snapDutyToMinNonZero( 63.0, 25.0 ), 63.0 );
    // Fractional midpoint boundaries and NaN guard.
    QCOMPARE( FanCurveEditorWidget::snapDutyToMinNonZero( 12.4, 25.0 ), 0.0 );
    QCOMPARE( FanCurveEditorWidget::snapDutyToMinNonZero( 12.5, 25.0 ), 25.0 );
    QCOMPARE( FanCurveEditorWidget::snapDutyToMinNonZero( std::numeric_limits< double >::quiet_NaN(), 25.0 ), 0.0 );
    // Default (0.0) preserves 20% for standalone widgets.
    QCOMPARE( FanCurveEditorWidget::snapDutyToMinNonZero( 20.0, 0.0 ), 20.0 );

    // Interactive drag test with setMinNonZeroDuty(25.0).
    FanCurveEditorWidget standalone;
    QCOMPARE( standalone.minNonZeroDuty(), 0.0 );
    standalone.resize( 400, 300 );
    standalone.setMinNonZeroDuty( 25.0 );
    standalone.setPoints( { { 20.0, 0.0 }, { 50.0, 50.0 }, { 100.0, 100.0 } } );
    standalone.show();
    QCoreApplication::processEvents();
    // Point 1 (50C, 50%) maps to (192.5, 130.0) in 400x300 (margins L80 R20 T28 B68, plotH=204).
    // Drag down into [12.5%, 25%) (y=191 -> ~20.1%) -> must snap to 25.0%.
    const QPoint startPos( 193, 130 );
    const QPoint snap25Pos( 193, 191 );
    QTest::mousePress( &standalone, Qt::LeftButton, Qt::NoModifier, startPos );
    QMouseEvent moveSnap25( QEvent::MouseMove, QPointF( snap25Pos ), QPointF( snap25Pos ),
                            Qt::NoButton, Qt::LeftButton, Qt::NoModifier );
    QCoreApplication::sendEvent( &standalone, &moveSnap25 );
    QTest::mouseRelease( &standalone, Qt::LeftButton, Qt::NoModifier, snap25Pos );
    QCOMPARE( standalone.points().at( 1 ).duty, 25.0 );

    // Drag further down below 12.5% (from y=181 [25%] to y=215 [~8.3%]) -> must snap to 0.0%.
    const QPoint pos25( 193, 181 );
    const QPoint snap0Pos( 193, 215 );
    QTest::mousePress( &standalone, Qt::LeftButton, Qt::NoModifier, pos25 );
    QMouseEvent moveSnap0( QEvent::MouseMove, QPointF( snap0Pos ), QPointF( snap0Pos ),
                           Qt::NoButton, Qt::LeftButton, Qt::NoModifier );
    QCoreApplication::sendEvent( &standalone, &moveSnap0 );
    QTest::mouseRelease( &standalone, Qt::LeftButton, Qt::NoModifier, snap0Pos );
    QCOMPARE( standalone.points().at( 1 ).duty, 0.0 );

    // FanControlTab must configure 25% minimum non-zero duty on CPU/GPU editors and keep 0% on WC fan editor.
    ProfileManager pm( nullptr );
    FanControlTab tab( nullptr, &pm, false );
    const auto editors = tab.findChildren< FanCurveEditorWidget * >();
    int ecEditorsChecked = 0;
    for ( FanCurveEditorWidget *ed : editors )
    {
      if ( ed->title() == QStringLiteral( "CPU Fan Curve" ) || ed->title() == QStringLiteral( "GPU Fan Curve" ) )
      {
        QCOMPARE( ed->minNonZeroDuty(), 25.0 );
        ++ecEditorsChecked;
      }
      else
      {
        QCOMPARE( ed->minNonZeroDuty(), 0.0 );
      }
    }
    QCOMPARE( ecEditorsChecked, 2 );
  }

  void testBatterySettingsEndOnlyAndChargingProfileLabels()
  {
    BatterySettingsWidget widget( nullptr );
    auto *modeCombo = widget.findChild< QComboBox * >( QStringLiteral( "globalChargingProfile" ) );
    auto *limitCombo = widget.findChild< QComboBox * >( QStringLiteral( "globalChargeLimit" ) );
    QVERIFY( modeCombo != nullptr );
    QVERIFY( limitCombo != nullptr );

    // X6AR55xY-style device: no start thresholds (0x07D0 absent), end thresholds present, 0x07A6 profiles present.
    QVariantMap x6Data;
    x6Data.insert( QStringLiteral( "GetChargingProfilesAvailable" ),
                   QStringLiteral( R"(["high_capacity","balanced","stationary"])" ) );
    x6Data.insert( QStringLiteral( "GetCurrentChargingProfile" ), QStringLiteral( "balanced" ) );
    x6Data.insert( QStringLiteral( "GetChargingPrioritiesAvailable" ), QStringLiteral( "[]" ) );
    x6Data.insert( QStringLiteral( "GetChargeStartAvailableThresholds" ), QStringLiteral( "[]" ) );
    x6Data.insert( QStringLiteral( "GetChargeEndAvailableThresholds" ), QStringLiteral( "[80,90,100]" ) );
    x6Data.insert( QStringLiteral( "GetChargeType" ), QStringLiteral( "Custom" ) );
    x6Data.insert( QStringLiteral( "GetChargeStartThreshold" ), -1 );
    x6Data.insert( QStringLiteral( "GetChargeEndThreshold" ), 80 );

    widget.applyLoadedData( x6Data );

    QCOMPARE( modeCombo->count(), 3 );
    QCOMPARE( modeCombo->itemText( modeCombo->findData( QStringLiteral( "high_capacity" ) ) ),
              QStringLiteral( "High Capacity (100%)" ) );
    QCOMPARE( modeCombo->itemText( modeCombo->findData( QStringLiteral( "balanced" ) ) ),
              QStringLiteral( "Balanced (~90%)" ) );
    QCOMPARE( modeCombo->itemText( modeCombo->findData( QStringLiteral( "stationary" ) ) ),
              QStringLiteral( "Stationary (~80%)" ) );
    QCOMPARE( modeCombo->currentData().toString(), QStringLiteral( "balanced" ) );

    // End-only labels must NOT display a start threshold range.
    QCOMPARE( limitCombo->itemText( limitCombo->findData( QStringLiteral( "reduced" ) ) ),
              QStringLiteral( "Reduced (90%)" ) );
    QCOMPARE( limitCombo->itemText( limitCombo->findData( QStringLiteral( "stationary" ) ) ),
              QStringLiteral( "Stationary (80%)" ) );
    QCOMPARE( limitCombo->currentData().toString(), QStringLiteral( "stationary" ) );

    // Device with both start and end thresholds retains start–end range labels.
    QVariantMap dualData = x6Data;
    dualData.insert( QStringLiteral( "GetChargeStartAvailableThresholds" ), QStringLiteral( "[40,60]" ) );
    dualData.insert( QStringLiteral( "GetChargeStartThreshold" ), 60 );
    dualData.insert( QStringLiteral( "GetChargeEndThreshold" ), 90 );
    widget.applyLoadedData( dualData );
    QCOMPARE( limitCombo->itemText( limitCombo->findData( QStringLiteral( "reduced" ) ) ),
              QStringLiteral( "Reduced (60–90%)" ) );
    QCOMPARE( limitCombo->itemText( limitCombo->findData( QStringLiteral( "stationary" ) ) ),
              QStringLiteral( "Stationary (40–80%)" ) );
    QCOMPARE( limitCombo->currentData().toString(), QStringLiteral( "reduced" ) );

    // End-only device without sysfs charge_type (GetChargeType == "") resolves active preset directly from end.
    QVariantMap noTypeData = x6Data;
    noTypeData.insert( QStringLiteral( "GetChargeType" ), QString() );
    noTypeData.insert( QStringLiteral( "GetChargeEndThreshold" ), 80 );
    widget.applyLoadedData( noTypeData );
    QCOMPARE( limitCombo->currentData().toString(), QStringLiteral( "stationary" ) );
    noTypeData.insert( QStringLiteral( "GetChargeEndThreshold" ), 100 );
    widget.applyLoadedData( noTypeData );
    QCOMPARE( limitCombo->currentData().toString(), QStringLiteral( "full" ) );
  }

  void testMainWindowMuxDdsAndReadOnlyGating()
  {
    MainWindow win;
    QVERIFY( win.m_muxBootModeCombo != nullptr );
    QVERIFY( win.m_muxApplyButton != nullptr );
    QVERIFY( win.m_muxStatusLabel != nullptr );
    win.m_experimentalRisksAccepted = true;

    // 1. Non-DDS X6AR55xY: supportsDds == false hides "dynamic"; writable == false makes controls read-only.
    QJsonObject nonDdsRo;
    nonDdsRo.insert( QStringLiteral( "available" ), true );
    nonDdsRo.insert( QStringLiteral( "activeGpu" ), QStringLiteral( "dgpu" ) );
    nonDdsRo.insert( QStringLiteral( "bootMode" ), QStringLiteral( "dgpu_only" ) );
    nonDdsRo.insert( QStringLiteral( "supportsDds" ), false );
    nonDdsRo.insert( QStringLiteral( "writable" ), false );
    win.applyMuxStateJson( nonDdsRo );

    QVERIFY( !win.m_muxSupportsDds );
    QVERIFY( !win.m_muxWritable );
    QCOMPARE( win.m_muxBootModeCombo->findData( QStringLiteral( "dynamic" ) ), -1 );
    QCOMPARE( win.m_muxBootModeCombo->currentData().toString(), QStringLiteral( "dgpu_only" ) );
    QVERIFY( !win.m_muxBootModeCombo->isEnabled() );
    QVERIFY( !win.m_muxApplyButton->isEnabled() );
    QVERIFY( win.m_muxStatusLabel->text().contains( QStringLiteral( "read-only" ), Qt::CaseInsensitive ) );

    // 2. FirmwareManaged controlMode also forces read-only even if writable is omitted.
    QJsonObject fwManaged;
    fwManaged.insert( QStringLiteral( "available" ), true );
    fwManaged.insert( QStringLiteral( "activeGpu" ), QStringLiteral( "igpu" ) );
    fwManaged.insert( QStringLiteral( "bootMode" ), QStringLiteral( "mshybrid" ) );
    fwManaged.insert( QStringLiteral( "supportsDds" ), true );
    fwManaged.insert( QStringLiteral( "controlMode" ), QStringLiteral( "FirmwareManaged" ) );
    win.applyMuxStateJson( fwManaged );

    QVERIFY( win.m_muxSupportsDds );
    QVERIFY( !win.m_muxWritable );
    QCOMPARE( win.m_muxBootModeCombo->findData( QStringLiteral( "dynamic" ) ), 0 );
    QVERIFY( !win.m_muxBootModeCombo->isEnabled() );
    QVERIFY( !win.m_muxApplyButton->isEnabled() );
    QVERIFY( win.m_muxStatusLabel->text().contains( QStringLiteral( "read-only" ), Qt::CaseInsensitive ) );

    // 3. Writable DDS system restores "dynamic" and clears read-only label.
    QJsonObject ddsRw;
    ddsRw.insert( QStringLiteral( "available" ), true );
    ddsRw.insert( QStringLiteral( "activeGpu" ), QStringLiteral( "dgpu" ) );
    ddsRw.insert( QStringLiteral( "bootMode" ), QStringLiteral( "dynamic" ) );
    ddsRw.insert( QStringLiteral( "supportsDds" ), true );
    ddsRw.insert( QStringLiteral( "writable" ), true );
    win.applyMuxStateJson( ddsRw );

    QVERIFY( win.m_muxSupportsDds );
    QVERIFY( win.m_muxWritable );
    QCOMPARE( win.m_muxBootModeCombo->findData( QStringLiteral( "dynamic" ) ), 0 );
    QCOMPARE( win.m_muxBootModeCombo->currentData().toString(), QStringLiteral( "dynamic" ) );
    QVERIFY( !win.m_muxStatusLabel->text().contains( QStringLiteral( "read-only" ), Qt::CaseInsensitive ) );

    // 4. Daemon supportedModes array filters combo entries and unknown bootMode clears m_lastMuxBootMode.
    QJsonObject subsetModes;
    subsetModes.insert( QStringLiteral( "available" ), true );
    subsetModes.insert( QStringLiteral( "activeGpu" ), QStringLiteral( "dgpu" ) );
    subsetModes.insert( QStringLiteral( "bootMode" ), QStringLiteral( "unknown" ) );
    subsetModes.insert( QStringLiteral( "supportsDds" ), false );
    subsetModes.insert( QStringLiteral( "writable" ), true );
    subsetModes.insert( QStringLiteral( "supportedModes" ),
                        QJsonArray{ QStringLiteral( "dgpu_only" ), QStringLiteral( "mshybrid" ) } );
    win.applyMuxStateJson( subsetModes );

    QCOMPARE( win.m_muxBootModeCombo->count(), 2 );
    QCOMPARE( win.m_muxBootModeCombo->findData( QStringLiteral( "dynamic" ) ), -1 );
    QCOMPARE( win.m_muxBootModeCombo->findData( QStringLiteral( "igpu_only" ) ), -1 );
    QVERIFY( win.m_muxBootModeCombo->findData( QStringLiteral( "dgpu_only" ) ) >= 0 );
    QVERIFY( win.m_muxBootModeCombo->findData( QStringLiteral( "mshybrid" ) ) >= 0 );
    QVERIFY( win.m_lastMuxBootMode.isEmpty() );

    // 5. Pending boot mode selects the staged target and surfaces cold reboot guidance.
    QJsonObject pendingMux;
    pendingMux.insert( QStringLiteral( "available" ), true );
    pendingMux.insert( QStringLiteral( "activeGpu" ), QStringLiteral( "dgpu" ) );
    pendingMux.insert( QStringLiteral( "bootMode" ), QStringLiteral( "dgpu_only" ) );
    pendingMux.insert( QStringLiteral( "pendingBootMode" ), QStringLiteral( "mshybrid" ) );
    pendingMux.insert( QStringLiteral( "coldRebootRequired" ), true );
    pendingMux.insert( QStringLiteral( "supportsDds" ), false );
    pendingMux.insert( QStringLiteral( "writable" ), true );
    win.applyMuxStateJson( pendingMux );

    QCOMPARE( win.m_muxBootModeCombo->currentData().toString(), QStringLiteral( "mshybrid" ) );
    QCOMPARE( win.m_lastMuxBootMode, QStringLiteral( "mshybrid" ) );
    QVERIFY( win.m_muxStatusLabel->text().contains( QStringLiteral( "cold reboot" ), Qt::CaseInsensitive ) );

    // 6. Pending boot mode staged via OemMagicVariable requires normal reboot (coldRebootRequired=false).
    QJsonObject oemPendingMux;
    oemPendingMux.insert( QStringLiteral( "available" ), true );
    oemPendingMux.insert( QStringLiteral( "activeGpu" ), QStringLiteral( "igpu" ) );
    oemPendingMux.insert( QStringLiteral( "bootMode" ), QStringLiteral( "mshybrid" ) );
    oemPendingMux.insert( QStringLiteral( "pendingBootMode" ), QStringLiteral( "dgpu_only" ) );
    oemPendingMux.insert( QStringLiteral( "coldRebootRequired" ), false );
    oemPendingMux.insert( QStringLiteral( "supportsDds" ), false );
    oemPendingMux.insert( QStringLiteral( "writable" ), true );
    win.applyMuxStateJson( oemPendingMux );

    QCOMPARE( win.m_muxBootModeCombo->currentData().toString(), QStringLiteral( "dgpu_only" ) );
    QCOMPARE( win.m_lastMuxBootMode, QStringLiteral( "dgpu_only" ) );
    QVERIFY( win.m_muxStatusLabel->text().contains( QStringLiteral( "(reboot required)" ), Qt::CaseInsensitive ) );
    QVERIFY( !win.m_muxStatusLabel->text().contains( QStringLiteral( "cold reboot" ), Qt::CaseInsensitive ) );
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
