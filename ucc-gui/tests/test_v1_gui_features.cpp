/*
 * SPDX-License-Identifier: GPL-3.0-or-later
 *
 * Regression tests for UCC-Revorked v1.0.0 GUI features:
 * - SystemMonitor parsing of live EC CPU limits (pl1W, pl2W, pl4W, tccLimitC, pmscMode)
 *   and dGPU limits (ctgpW, dynamicBoostW)
 * - DashboardTab formatting and auto-hide/show behavior for m_cpuLimitsRow and m_dGpuExtraRow
 */

#include <QtTest/QtTest>
#include <QLabel>
#include <QSignalSpy>
#include <QJsonDocument>
#include <QJsonObject>
#include <QVariantMap>
#include <QWidget>

#include "DashboardTab.hpp"
#include "FluentTheme.hpp"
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
};

QTEST_MAIN( TestV1GuiFeatures )
#include "test_v1_gui_features.moc"
