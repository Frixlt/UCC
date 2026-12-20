// SPDX-License-Identifier: GPL-3.0-or-later
/*
 *
 * Regression tests for UCC-Revorked v1.0.0 GUI features:
 * - SystemMonitor parsing of live EC CPU limits (pl1W, pl2W, pl4W, tccLimitC, pmscMode)
 *   and dGPU limits (ctgpW, dynamicBoostW)
 * - DashboardTab formatting, auto-hide/show behavior, WC enable/poll generation split,
 *   and initial "Disconnected" status emission
 * - ProfileManager::activeAutoControlWC() reset on profile switches and disconnect
 */

#include <QtTest/QtTest>
#include <QCoreApplication>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QLabel>
#include <QDBusPendingCallWatcher>
#include <QDBusServiceWatcher>
#include <QSignalSpy>
#include <QSlider>
#include <QVariantMap>
#include <QWidget>

#include "AsyncOpSlot.hpp"
#include "DashboardTab.hpp"
#include "FluentTheme.hpp"
#include "HardwareTab.hpp"
#include "ProfileManager.hpp"
#include "SystemMonitor.hpp"
#include "UccdClient.hpp"

namespace
{

QVariantMap makeCpuSnapshot( const QString &cpuPowerJson )
{
  QVariantMap snap;
  snap.insert( QStringLiteral( "GetCpuPowerValuesJSON" ), cpuPowerJson );
  return snap;
}

QVariantMap makeDGpuSnapshot( const QString &dgpuInfoJson )
{
  QVariantMap snap;
  snap.insert( QStringLiteral( "GetDGpuInfoValuesJSON" ), dgpuInfoJson );
  return snap;
}

} // namespace

class TestV1GuiFeatures : public QObject
{
  Q_OBJECT

private slots:
  void testFanProfileReferences()
  {
    ucc::ProfileManager profiles( nullptr, nullptr, true );
    profiles.m_activeFanProfileId = "max perfomance";
    profiles.m_builtinFanProfilesData = QJsonDocument::fromJson( R"([
      {"id":"fan-silent", "name":"Silent [Built-in]"},
      {"id":"fan-balanced", "name":"Balanced [Built-in]"}
    ])" ).array();
    profiles.m_customFanProfilesData = QJsonDocument::fromJson( R"([
      {"id":"fan-1", "name":"max perfomance"},
      {"id":"fan-2", "name":"fan-1"}
    ])" ).array();
    QCOMPARE( profiles.activeFanProfileId(), QStringLiteral( "fan-1" ) );
    QCOMPARE( profiles.resolveFanProfileId( "  MAX Perfomance " ), QStringLiteral( "fan-1" ) );
    QCOMPARE( profiles.resolveFanProfileId( "fan-1" ), QStringLiteral( "fan-1" ) );
    QCOMPARE( profiles.resolveFanProfileId( "balanced" ), QStringLiteral( "fan-balanced" ) );
    QCOMPARE( profiles.resolveFanProfileId( "Silent [Built-in]" ), QStringLiteral( "fan-silent" ) );
    QCOMPARE( profiles.resolveFanProfileId( "missing" ), QStringLiteral( "missing" ) );
    profiles.m_customFanProfilesData.append( QJsonObject{{"id", "fan-3"}, {"name", "max perfomance"}} );
    QCOMPARE( profiles.activeFanProfileId(), QStringLiteral( "max perfomance" ) );
  }

  void testSystemMonitorParsesCpuLimits()
  {
    ucc::UccdClient client;
    ucc::SystemMonitor monitor( &client );
    QSignalSpy limitsSpy( &monitor, &ucc::SystemMonitor::cpuLimitsChanged );

    QCOMPARE( monitor.cpuPl1W(), -1 );
    QCOMPARE( monitor.cpuPl2W(), -1 );
    QCOMPARE( monitor.cpuPl4W(), -1 );
    QCOMPARE( monitor.cpuTccLimitC(), -1 );
    QVERIFY( monitor.cpuPmscMode().isEmpty() );

    monitor.applyMonitoringSnapshot( makeCpuSnapshot(
      QStringLiteral( R"({"powerDraw": 38.4, "pl1W": 45, "pl2W": 65, "pl4W": 115, "tccLimitC": 90, "pmscMode": "gaming"})" ) ) );

    QCOMPARE( limitsSpy.count(), 1 );
    QCOMPARE( monitor.cpuPl1W(), 45 );
    QCOMPARE( monitor.cpuPl2W(), 65 );
    QCOMPARE( monitor.cpuPl4W(), 115 );
    QCOMPARE( monitor.cpuTccLimitC(), 90 );
    QCOMPARE( monitor.cpuPmscMode(), QStringLiteral( "gaming" ) );

    // Re-applying identical values must not emit a redundant signal
    monitor.applyMonitoringSnapshot( makeCpuSnapshot(
      QStringLiteral( R"({"powerDraw": 40.1, "pl1W": 45, "pl2W": 65, "pl4W": 115, "tccLimitC": 90, "pmscMode": "gaming"})" ) ) );
    QCOMPARE( limitsSpy.count(), 1 );

    // Verify all 4 valid pmscMode strings from CONTRACT.md
    for ( const QString &mode : { QStringLiteral( "office" ), QStringLiteral( "turbo" ), QStringLiteral( "custom" ) } )
    {
      monitor.applyMonitoringSnapshot( makeCpuSnapshot(
        QStringLiteral( R"({"pl1W": 45, "pmscMode": "%1"})" ).arg( mode ) ) );
      QCOMPARE( monitor.cpuPmscMode(), mode );
    }
  }

  void testSystemMonitorCpuLimitsAbsentAndInvalid()
  {
    ucc::UccdClient client;
    ucc::SystemMonitor monitor( &client );

    // Populate first
    monitor.applyMonitoringSnapshot( makeCpuSnapshot(
      QStringLiteral( R"({"pl1W": 55, "pl2W": 80, "pl4W": 120, "tccLimitC": 85, "pmscMode": "turbo"})" ) ) );
    QCOMPARE( monitor.cpuPl1W(), 55 );
    QCOMPARE( monitor.cpuPmscMode(), QStringLiteral( "turbo" ) );

    // Invalid / negative / zero / unknown mode values must normalize to absent
    monitor.applyMonitoringSnapshot( makeCpuSnapshot(
      QStringLiteral( R"({"pl1W": 0, "pl2W": -10, "pl4W": null, "tccLimitC": 0, "pmscMode": "unknown_mode"})" ) ) );
    QCOMPARE( monitor.cpuPl1W(), -1 );
    QCOMPARE( monitor.cpuPl2W(), -1 );
    QCOMPARE( monitor.cpuPl4W(), -1 );
    QCOMPARE( monitor.cpuTccLimitC(), -1 );
    QVERIFY( monitor.cpuPmscMode().isEmpty() );
  }

  void testSystemMonitorParsesDGpuLimits()
  {
    ucc::UccdClient client;
    ucc::SystemMonitor monitor( &client );
    QSignalSpy dgpuSpy( &monitor, &ucc::SystemMonitor::dGpuLimitsChanged );

    QCOMPARE( monitor.dGpuCtgpW(), -1 );
    QCOMPARE( monitor.dGpuDynamicBoostW(), -1 );

    monitor.applyMonitoringSnapshot( makeDGpuSnapshot(
      QStringLiteral( R"({"temp": 64, "powerDraw": 95.0, "ctgpW": 115, "dynamicBoostW": 25})" ) ) );
    QCOMPARE( dgpuSpy.count(), 1 );
    QCOMPARE( monitor.dGpuCtgpW(), 115 );
    QCOMPARE( monitor.dGpuDynamicBoostW(), 25 );

    // dynamicBoostW == 0 is valid (0..=25 W range per CONTRACT.md)
    monitor.applyMonitoringSnapshot( makeDGpuSnapshot(
      QStringLiteral( R"({"ctgpW": 115, "dynamicBoostW": 0})" ) ) );
    QCOMPARE( dgpuSpy.count(), 2 );
    QCOMPARE( monitor.dGpuCtgpW(), 115 );
    QCOMPARE( monitor.dGpuDynamicBoostW(), 0 );

    // Absent / negative fields clear values
    monitor.applyMonitoringSnapshot( makeDGpuSnapshot(
      QStringLiteral( R"({"ctgpW": -1, "dynamicBoostW": -5})" ) ) );
    QCOMPARE( dgpuSpy.count(), 3 );
    QCOMPARE( monitor.dGpuCtgpW(), -1 );
    QCOMPARE( monitor.dGpuDynamicBoostW(), -1 );
  }

  void testFormatCpuLimitsSummary()
  {
    QCOMPARE(
      ucc::DashboardTab::formatCpuLimitsSummary( 45, 65, 115, 90, QStringLiteral( "gaming" ) ),
      QStringLiteral( "PL1 45W / PL2 65W / PL4 115W · TCC 90°C · Gaming" ) );

    QCOMPARE(
      ucc::DashboardTab::formatCpuLimitsSummary( 35, 55, -1, -1, QStringLiteral( "office" ) ),
      QStringLiteral( "PL1 35W / PL2 55W · Office" ) );

    QCOMPARE(
      ucc::DashboardTab::formatCpuLimitsSummary( -1, -1, -1, 85, QString() ),
      QStringLiteral( "TCC 85°C" ) );

    QCOMPARE(
      ucc::DashboardTab::formatCpuLimitsSummary( -1, -1, -1, -1, QStringLiteral( "custom" ) ),
      QStringLiteral( "Custom" ) );

    QCOMPARE(
      ucc::DashboardTab::formatCpuLimitsSummary( -1, -1, -1, -1, QStringLiteral( "invalid" ) ),
      QString() );

    QCOMPARE(
      ucc::DashboardTab::formatCpuLimitsSummary( -1, -1, -1, -1, QString() ),
      QString() );
  }

  void testFormatDGpuLimitsSummary()
  {
    QCOMPARE(
      ucc::DashboardTab::formatDGpuLimitsSummary( 115, 25 ),
      QStringLiteral( "cTGP 115W / DB 25W" ) );

    QCOMPARE(
      ucc::DashboardTab::formatDGpuLimitsSummary( 115, 0 ),
      QStringLiteral( "cTGP 115W / DB 0W" ) );

    QCOMPARE(
      ucc::DashboardTab::formatDGpuLimitsSummary( 140, -1 ),
      QStringLiteral( "cTGP 140W" ) );

    QCOMPARE(
      ucc::DashboardTab::formatDGpuLimitsSummary( -1, 15 ),
      QStringLiteral( "DB 15W" ) );

    QCOMPARE(
      ucc::DashboardTab::formatDGpuLimitsSummary( -1, -1 ),
      QString() );
  }

  void testDashboardTabAutoShowsAndHidesLimitRows()
  {
    ucc::UccdClient client;
    ucc::SystemMonitor monitor( &client );
    ucc::ProfileManager profileManager( &client );
    ucc::DashboardTab dashboard( &monitor, &profileManager, false );

    auto *cpuLimitsRow = dashboard.findChild< QWidget * >( QStringLiteral( "cpuLimitsRow" ) );
    auto *cpuLimitsLabel = dashboard.findChild< QLabel * >( QStringLiteral( "cpuLimitsLabel" ) );
    auto *gpuExtraRow = dashboard.findChild< QWidget * >( QStringLiteral( "gpuDetails" ) );
    auto *gpuPowerLimitsLabel = dashboard.findChild< QLabel * >( QStringLiteral( "gpuPowerLimitsLabel" ) );

    QVERIFY( cpuLimitsRow != nullptr );
    QVERIFY( cpuLimitsLabel != nullptr );
    QVERIFY( gpuExtraRow != nullptr );
    QVERIFY( gpuPowerLimitsLabel != nullptr );

    // Hidden initially when daemon has not provided any EC limits
    QVERIFY( cpuLimitsRow->isHidden() );
    QVERIFY( gpuExtraRow->isHidden() );
    QVERIFY( gpuPowerLimitsLabel->isHidden() );

    // Providing CPU EC limits shows m_cpuLimitsRow with formatted text
    monitor.applyMonitoringSnapshot( makeCpuSnapshot(
      QStringLiteral( R"({"pl1W": 45, "pl2W": 65, "pl4W": 115, "tccLimitC": 90, "pmscMode": "turbo"})" ) ) );
    QVERIFY( !cpuLimitsRow->isHidden() );
    QCOMPARE( cpuLimitsLabel->text(), QStringLiteral( "PL1 45W / PL2 65W / PL4 115W · TCC 90°C · Turbo" ) );

    // Verify 105 °C TCC ceiling (offset = 0) formats and displays cleanly
    monitor.applyMonitoringSnapshot( makeCpuSnapshot(
      QStringLiteral( R"({"pl1W": 80, "pl2W": 115, "pl4W": 140, "tccLimitC": 105, "pmscMode": "custom"})" ) ) );
    QCOMPARE( monitor.cpuTccLimitC(), 105 );
    QCOMPARE( cpuLimitsLabel->text(), QStringLiteral( "PL1 80W / PL2 115W / PL4 140W · TCC 105°C · Custom" ) );

    // Clearing CPU EC limits automatically hides m_cpuLimitsRow
    monitor.applyMonitoringSnapshot( makeCpuSnapshot( QStringLiteral( R"({"powerDraw": 12.0})" ) ) );
    QVERIFY( cpuLimitsRow->isHidden() );

    // Providing dGPU cTGP / DB shows m_dGpuExtraRow and m_gpuPowerLimitsLabel
    monitor.applyMonitoringSnapshot( makeDGpuSnapshot(
      QStringLiteral( R"({"ctgpW": 120, "dynamicBoostW": 25})" ) ) );
    QVERIFY( !gpuExtraRow->isHidden() );
    QVERIFY( !gpuPowerLimitsLabel->isHidden() );
    QCOMPARE( gpuPowerLimitsLabel->text(), QStringLiteral( "cTGP 120W / DB 25W" ) );

    // Clearing dGPU limits (with no NVML metrics) hides both label and m_dGpuExtraRow
    monitor.applyMonitoringSnapshot( makeDGpuSnapshot( QStringLiteral( R"({"temp": 40})" ) ) );
    QVERIFY( gpuPowerLimitsLabel->isHidden() );
    QVERIFY( gpuExtraRow->isHidden() );
  }

  void testFluentThemeStylesCpuLimitsRow()
  {
    ucc::FluentTheme::apply( *qApp );
    const QString sheet = qApp->styleSheet();
    QVERIFY( sheet.contains( QStringLiteral( "QWidget#cpuLimitsRow" ) ) );
    QVERIFY( sheet.contains( QStringLiteral( "QWidget#gpuDetails" ) ) );
  }

  void testModeButtonAsyncDisconnectedFailsCleanly()
  {
    ucc::UccdClient client;
    QVERIFY2( !client.isConnected(),
              "testModeButtonAsyncDisconnectedFailsCleanly must run on an isolated bus without a live uccd" );

    bool getCalled = false;
    std::optional< std::string > gotAction;
    QString gotErr;
    client.getModeButtonActionAsync( this, [&]( const std::optional< std::string > &act, const QString &err ) {
      getCalled = true;
      gotAction = act;
      gotErr = err;
    } );
    QTRY_VERIFY_WITH_TIMEOUT( getCalled, 3000 );
    QVERIFY( !gotAction.has_value() );
    QVERIFY( !gotErr.isEmpty() );

    bool setCalled = false;
    bool setOk = true;
    client.setModeButtonActionAsync( "cycle_profiles", this, [&]( bool ok, const QString & ) {
      setCalled = true;
      setOk = ok;
    } );
    QTRY_VERIFY_WITH_TIMEOUT( setCalled, 3000 );
    QVERIFY( !setOk );
  }

  void testDashboardTabWaterCoolerEnablePollGenerationSplit()
  {
    ucc::UccdClient client;
    ucc::SystemMonitor monitor( &client );
    ucc::ProfileManager profileManager( &client );
    ucc::DashboardTab dashboard( &monitor, &profileManager, true );

    QCOMPARE( dashboard.m_waterCoolerEnableOp.gen, quint64( 0 ) );
    QCOMPARE( dashboard.m_waterCoolerReadOp.gen, quint64( 0 ) );

    // Detach disconnected client so updateWaterCoolerStatus() exercises async polling
    // and generation-split transitions on the isolated offscreen bus.
    dashboard.m_uccdClient = nullptr;
    dashboard.show();
    QCoreApplication::processEvents();

    // Showing with initial disabled state advances readGen and sets status to Disabled,
    // without advancing enableGen so an in-flight startup IsWaterCoolerEnabled reply is not discarded.
    QVERIFY( dashboard.m_waterCoolerEnableCheckBox != nullptr );
    QVERIFY( !dashboard.m_waterCoolerEnableCheckBox->isChecked() );
    const quint64 enableGenAfterShow = dashboard.m_waterCoolerEnableOp.gen;
    const quint64 readGenAfterShow = dashboard.m_waterCoolerReadOp.gen;
    QCOMPARE( enableGenAfterShow, quint64( 0 ) );
    QVERIFY( readGenAfterShow >= quint64( 1 ) );
    QCOMPARE( dashboard.m_waterCoolerStatusLabel->text(), QStringLiteral( "Disabled" ) );

    // Enabling invalidates stale IsWaterCoolerEnabled reads (m_waterCoolerEnableGen) and starts a status poll.
    dashboard.setWaterCoolerEnabled( true );
    QVERIFY( dashboard.m_waterCoolerEnableCheckBox->isChecked() );
    QVERIFY( dashboard.m_waterCoolerReadOp.busy );
    QCOMPARE( dashboard.m_waterCoolerEnableOp.gen, enableGenAfterShow + quint64( 1 ) );
    QCOMPARE( dashboard.m_waterCoolerReadOp.gen, readGenAfterShow + quint64( 1 ) );

    // Disconnect invalidates both in-flight status polls (m_waterCoolerReadOp) and enable reads (m_waterCoolerEnableOp).
    dashboard.onConnectionStatusChanged( false );
    QVERIFY( !dashboard.m_waterCoolerReadOp.busy );
    QCOMPARE( dashboard.m_waterCoolerReadOp.gen, readGenAfterShow + quint64( 2 ) );
    QCOMPARE( dashboard.m_waterCoolerEnableOp.gen, enableGenAfterShow + quint64( 2 ) );

    // Start a fresh poll while enabled, then immediately disable before the queued poll replies run.
    // Stale poll responses must be discarded and must not clobber the newer disabled state.
    const quint64 pollGenBeforeDisable = dashboard.m_waterCoolerReadOp.gen;
    const quint64 enableGenBeforeDisable = dashboard.m_waterCoolerEnableOp.gen;
    dashboard.setWaterCoolerEnabled( true );
    QVERIFY( dashboard.m_waterCoolerReadOp.busy );

    dashboard.setWaterCoolerEnabled( false );
    QVERIFY( !dashboard.m_waterCoolerEnableCheckBox->isChecked() );
    QVERIFY( !dashboard.m_waterCoolerReadOp.busy );
    QCOMPARE( dashboard.m_waterCoolerReadOp.gen, pollGenBeforeDisable + quint64( 2 ) );
    QVERIFY( dashboard.m_waterCoolerEnableOp.gen > enableGenBeforeDisable );
    QCOMPARE( dashboard.m_waterCoolerStatusLabel->text(), QStringLiteral( "Disabled" ) );

    // Drain queued D-Bus batch callbacks from the superseded poll deterministically.
    QTRY_COMPARE_WITH_TIMEOUT( dashboard.findChildren< QDBusPendingCallWatcher * >().size(), 0, 3000 );
    QCoreApplication::processEvents();
    QVERIFY( !dashboard.m_waterCoolerEnableCheckBox->isChecked() );
    QVERIFY( !dashboard.m_waterCoolerReadOp.busy );
    QVERIFY( !dashboard.m_waterCoolerConnected );
    QCOMPARE( dashboard.m_waterCoolerStatusLabel->text(), QStringLiteral( "Disabled" ) );
  }

  void testDashboardTabWaterCoolerInitialDisconnectedEmit()
  {
    ucc::UccdClient client;
    ucc::SystemMonitor monitor( &client );
    ucc::ProfileManager profileManager( &client );
    ucc::DashboardTab dashboard( &monitor, &profileManager, true );

    // Label initializes to "Disconnected", while m_lastEmittedWaterCoolerStatus starts empty
    // so the initial disconnect still emits waterCoolerStatusChanged for the sidebar/status bar.
    QVERIFY( dashboard.m_waterCoolerStatusLabel != nullptr );
    QCOMPARE( dashboard.m_waterCoolerStatusLabel->text(), QStringLiteral( "Disconnected" ) );
    QVERIFY( dashboard.m_lastEmittedWaterCoolerStatus.isEmpty() );

    QSignalSpy statusSpy( &dashboard, &ucc::DashboardTab::waterCoolerStatusChanged );
    emit client.connectionStatusChanged( false );
    QCOMPARE( statusSpy.count(), 1 );
    QCOMPARE( statusSpy.at( 0 ).at( 0 ).toString(), QStringLiteral( "Water Cooler: Disconnected" ) );
    QCOMPARE( dashboard.m_lastEmittedWaterCoolerStatus, QStringLiteral( "Disconnected" ) );

    // Transition to "Disabled" emits once, and repeated refreshes with the same status are deduplicated.
    dashboard.m_uccdClient = nullptr;
    dashboard.show();
    QCoreApplication::processEvents();
    QCOMPARE( statusSpy.count(), 2 );
    QCOMPARE( statusSpy.at( 1 ).at( 0 ).toString(), QStringLiteral( "Water Cooler: Disabled" ) );

    dashboard.refreshWaterCoolerStatus();
    QCOMPARE( statusSpy.count(), 2 );

    // Unsupported hardware must not emit waterCoolerStatusChanged on disconnect.
    ucc::DashboardTab unsupportedDashboard( &monitor, &profileManager, false );
    QSignalSpy unsupportedSpy( &unsupportedDashboard, &ucc::DashboardTab::waterCoolerStatusChanged );
    emit client.connectionStatusChanged( false );
    QCOMPARE( unsupportedSpy.count(), 0 );
  }

  void testProfileManagerActiveAutoControlWCReset()
  {
    ucc::UccdClient client;
    ucc::ProfileManager profileManager( &client );

    QVERIFY( !profileManager.activeAutoControlWC().has_value() );

    // Seed default profiles so onProfileChanged() does not trigger a synchronous D-Bus refresh.
    QJsonObject defaultProfile;
    defaultProfile.insert( QStringLiteral( "id" ), QStringLiteral( "profile-a" ) );
    defaultProfile.insert( QStringLiteral( "name" ), QStringLiteral( "Profile A" ) );
    profileManager.m_defaultProfilesData = QJsonArray{ defaultProfile };
    profileManager.m_activeProfileId = QStringLiteral( "profile-a" );
    profileManager.m_activeAutoControlWC = true;

    QVERIFY( profileManager.activeAutoControlWC().has_value() );
    QCOMPARE( *profileManager.activeAutoControlWC(), true );

    // Re-emitting the same profile ID must not clear activeAutoControlWC.
    emit client.profileChanged( QStringLiteral( "profile-a" ), QString(), QString() );
    QVERIFY( profileManager.activeAutoControlWC().has_value() );
    QCOMPARE( *profileManager.activeAutoControlWC(), true );

    // Switching to a different profile via daemon signal must reset activeAutoControlWC.
    emit client.profileChanged( QStringLiteral( "profile-b" ), QString(), QString() );
    QCOMPARE( profileManager.activeProfileId(), QStringLiteral( "profile-b" ) );
    QVERIFY( !profileManager.activeAutoControlWC().has_value() );

    // Power state change must not overwrite activeProfileId from stateMap (daemon
    // may be on an unapplied or temporary profile); active profile updates come from
    // daemon profileChanged / GetActiveProfileJSON and reset activeAutoControlWC.
    profileManager.m_stateMap.insert( QStringLiteral( "power_bat" ), QStringLiteral( "profile-bat" ) );
    profileManager.m_activeAutoControlWC = false;
    QVERIFY( profileManager.activeAutoControlWC().has_value() );
    QCOMPARE( *profileManager.activeAutoControlWC(), false );

    emit client.powerStateChanged( QStringLiteral( "power_bat" ) );
    QCOMPARE( profileManager.activeProfileId(), QStringLiteral( "profile-b" ) );

    emit client.profileChanged( QStringLiteral( "profile-bat" ), QString(), QString() );
    QCOMPARE( profileManager.activeProfileId(), QStringLiteral( "profile-bat" ) );
    QVERIFY( !profileManager.activeAutoControlWC().has_value() );

    // Disconnecting from uccd must reset activeAutoControlWC.
    profileManager.m_activeAutoControlWC = true;
    QVERIFY( profileManager.activeAutoControlWC().has_value() );
    emit client.connectionStatusChanged( false );
    QVERIFY( !profileManager.activeAutoControlWC().has_value() );
    QVERIFY( !profileManager.isConnected() );

    // Refreshing profiles (updateProfiles) must reset stale activeAutoControlWC before re-querying.
    profileManager.m_activeAutoControlWC = true;
    QVERIFY( profileManager.activeAutoControlWC().has_value() );
    profileManager.refresh( false );
    QVERIFY( !profileManager.activeAutoControlWC().has_value() );
  }

  // F-39: AsyncOpSlot::invalidateReads() discards in-flight read replies after a push signal
  // without disturbing write generation or busy state.
  void testAsyncOpSlotInvalidateReadsDiscardsStaleRead()
  {
    ucc::AsyncOpSlot slot;
    const quint64 readGen1 = slot.beginRead();
    QVERIFY( slot.isCurrentRead( readGen1 ) );
    QCOMPARE( slot.gen, quint64( 0 ) );
    QVERIFY( !slot.busy );

    // Push signal arrives -> invalidateReads() invalidates delayed readGen1.
    slot.invalidateReads();
    QVERIFY( !slot.isCurrentRead( readGen1 ) );
    QCOMPARE( slot.gen, quint64( 0 ) );
    QVERIFY( !slot.busy );

    // A subsequent read succeeds, and invalidateReads() while a write is busy preserves write state.
    const quint64 writeGen = slot.begin();
    QVERIFY( slot.busy );
    QVERIFY( slot.isCurrent( writeGen ) );
    const quint64 readGen2 = slot.beginRead();
    QVERIFY( slot.isCurrentRead( readGen2 ) );
    slot.invalidateReads();
    QVERIFY( !slot.isCurrentRead( readGen2 ) );
    QVERIFY( slot.busy );
    QVERIFY( slot.isCurrent( writeGen ) );
    slot.finish( writeGen );
    QVERIFY( !slot.busy );
  }

  // F-40: DashboardTab ignores IsWaterCoolerEnabled readbacks while WC enable toggle is busy.
  void testDashboardTabIgnoresWcReadbackWhileBusy()
  {
    ucc::UccdClient client;
    ucc::SystemMonitor monitor( &client );
    ucc::ProfileManager profileManager( &client );
    ucc::DashboardTab dashboard( &monitor, &profileManager, true );

    const quint64 inFlightRead = dashboard.m_waterCoolerEnableOp.beginRead();
    QVERIFY( dashboard.m_waterCoolerEnableOp.isCurrentRead( inFlightRead ) );

    dashboard.setWaterCoolerEnableBusy( true );
    QVERIFY( dashboard.m_wcEnableBusy );
    QVERIFY( !dashboard.m_waterCoolerEnableCheckBox->isEnabled() );
    QVERIFY( !dashboard.m_waterCoolerEnableOp.isCurrentRead( inFlightRead ) );

    dashboard.setWaterCoolerEnableBusy( false );
    QVERIFY( !dashboard.m_wcEnableBusy );
  }

  // F-41: HardwareTab subscribes to UccdClient::connectionStatusChanged instead of a private QDBusServiceWatcher.
  void testHardwareTabFollowsUccdClientConnectionStatus()
  {
    ucc::UccdClient client;
    ucc::SystemMonitor monitor( &client );
    ucc::HardwareTab hwTab( &monitor, nullptr, &client );

    QVERIFY2( hwTab.findChildren< QDBusServiceWatcher * >().isEmpty(),
              "HardwareTab must not create a private QDBusServiceWatcher" );
    QCOMPARE( hwTab.isDaemonConnected(), client.isConnected() );

    emit client.connectionStatusChanged( true );
    QVERIFY( hwTab.isDaemonConnected() );

    emit client.connectionStatusChanged( false );
    QVERIFY( !hwTab.isDaemonConnected() );
    auto *slider = hwTab.findChild< QSlider * >( QStringLiteral( "displayBrightnessSlider" ) );
    QVERIFY( slider != nullptr );
    QVERIFY( !slider->isEnabled() );
  }
};

QTEST_MAIN( TestV1GuiFeatures )
#include "test_v1_gui_features.moc"
