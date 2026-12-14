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

#pragma once

#include <QObject>
#include <QString>
#include <QStringList>
#include <QTimer>
#include <QElapsedTimer>
#include <limits>
#include <memory>
#include <optional>
#include "UccdClient.hpp"

namespace ucc
{

/**
 * @brief System monitoring for Qt Widgets UI
 *
 * Provides real-time system metrics
 */
class SystemMonitor : public QObject
{
  Q_OBJECT
  Q_PROPERTY( QString cpuTemp READ cpuTemp NOTIFY cpuTempChanged )
  Q_PROPERTY( QString cpuFrequency READ cpuFrequency NOTIFY cpuFrequencyChanged )
  Q_PROPERTY( QString cpuPower READ cpuPower NOTIFY cpuPowerChanged )
  Q_PROPERTY( QString gpuTemp READ gpuTemp NOTIFY gpuTempChanged )
  Q_PROPERTY( QString gpuFanTemp READ gpuFanTemp NOTIFY gpuFanTempChanged )
  Q_PROPERTY( QString gpuFrequency READ gpuFrequency NOTIFY gpuFrequencyChanged )
  Q_PROPERTY( QString gpuPower READ gpuPower NOTIFY gpuPowerChanged )
  Q_PROPERTY( QString iGpuFrequency READ iGpuFrequency NOTIFY iGpuFrequencyChanged )
  Q_PROPERTY( QString iGpuPower READ iGpuPower NOTIFY iGpuPowerChanged )
  Q_PROPERTY( QString iGpuTemp READ iGpuTemp NOTIFY iGpuTempChanged )
  Q_PROPERTY( QString cpuFanSpeed READ cpuFanSpeed NOTIFY fanSpeedChanged )
  Q_PROPERTY( QString gpuFanSpeed READ gpuFanSpeed NOTIFY gpuFanSpeedChanged )
  Q_PROPERTY( int cpuFanRpm READ cpuFanRpm NOTIFY cpuFanRpmChanged )
  Q_PROPERTY( int gpuFanRpm READ gpuFanRpm NOTIFY gpuFanRpmChanged )
  Q_PROPERTY( int dGpuComputeUtil   READ dGpuComputeUtil   NOTIFY dGpuComputeUtilChanged )
  Q_PROPERTY( int dGpuMemoryUtil    READ dGpuMemoryUtil    NOTIFY dGpuMemoryUtilChanged )
  Q_PROPERTY( int dGpuPstate        READ dGpuPstate        NOTIFY dGpuPstateChanged )
  Q_PROPERTY( int dGpuGrClockOffset  READ dGpuGrClockOffset  NOTIFY dGpuGrClockOffsetChanged )
  Q_PROPERTY( int dGpuMemClockOffset READ dGpuMemClockOffset NOTIFY dGpuMemClockOffsetChanged )
  Q_PROPERTY( int cpuPl1W READ cpuPl1W NOTIFY cpuLimitsChanged )
  Q_PROPERTY( int cpuPl2W READ cpuPl2W NOTIFY cpuLimitsChanged )
  Q_PROPERTY( int cpuPl4W READ cpuPl4W NOTIFY cpuLimitsChanged )
  Q_PROPERTY( int cpuTccLimitC READ cpuTccLimitC NOTIFY cpuLimitsChanged )
  Q_PROPERTY( QString cpuPmscMode READ cpuPmscMode NOTIFY cpuLimitsChanged )
  Q_PROPERTY( int dGpuCtgpW READ dGpuCtgpW NOTIFY dGpuLimitsChanged )
  Q_PROPERTY( int dGpuDynamicBoostW READ dGpuDynamicBoostW NOTIFY dGpuLimitsChanged )
  Q_PROPERTY( QString waterCoolerFanSpeed READ waterCoolerFanSpeed NOTIFY waterCoolerFanSpeedChanged )
  Q_PROPERTY( QString waterCoolerPumpLevel READ waterCoolerPumpLevel NOTIFY waterCoolerPumpLevelChanged )
  Q_PROPERTY( int displayBrightness READ displayBrightness WRITE setDisplayBrightness NOTIFY displayBrightnessChanged )
  Q_PROPERTY( bool webcamEnabled READ webcamEnabled WRITE setWebcamEnabled NOTIFY webcamEnabledChanged )
  Q_PROPERTY( bool fnLock READ fnLock WRITE setFnLock NOTIFY fnLockChanged )
  Q_PROPERTY( bool monitoringActive READ monitoringActive WRITE setMonitoringActive NOTIFY monitoringActiveChanged )

public:
  explicit SystemMonitor( UccdClient *client = nullptr, QObject *parent = nullptr );
  ~SystemMonitor() override;

  QString cpuTemp() const { return m_cpuTemp; }
  QString cpuFrequency() const { return m_cpuFrequency; }
  QString cpuPower() const { return m_cpuPower; }
  QString gpuTemp() const { return m_gpuTemp; }
  QString gpuFanTemp() const { return m_gpuFanTemp; }
  QString gpuFrequency() const { return m_gpuFrequency; }
  QString gpuPower() const { return m_gpuPower; }
  QString iGpuFrequency() const { return m_iGpuFrequency; }
  QString iGpuPower() const { return m_iGpuPower; }
  QString iGpuTemp() const { return m_iGpuTemp; }
  QString cpuFanSpeed() const { return m_fanSpeed; }
  QString gpuFanSpeed() const { return m_gpuFanSpeed; }
  int cpuFanRpm() const { return m_cpuFanRpm; }
  int gpuFanRpm() const { return m_gpuFanRpm; }
  int dGpuComputeUtil()    const { return m_dGpuComputeUtil; }
  int dGpuMemoryUtil()     const { return m_dGpuMemoryUtil; }
  int dGpuPstate()         const { return m_dGpuPstate; }
  int dGpuGrClockOffset()  const { return m_dGpuGrClockOffset; }
  int dGpuMemClockOffset() const { return m_dGpuMemClockOffset; }
  int cpuPl1W() const { return m_cpuPl1W; }
  int cpuPl2W() const { return m_cpuPl2W; }
  int cpuPl4W() const { return m_cpuPl4W; }
  int cpuTccLimitC() const { return m_cpuTccLimitC; }
  QString cpuPmscMode() const { return m_cpuPmscMode; }
  int dGpuCtgpW() const { return m_dGpuCtgpW; }
  int dGpuDynamicBoostW() const { return m_dGpuDynamicBoostW; }

  void applyMonitoringSnapshot( const QVariantMap &snapshot,
                                bool allowBrightnessUpdate = true,
                                bool allowWebcamUpdate = true,
                                bool allowFnLockUpdate = true );
  QString waterCoolerFanSpeed() const { return m_waterCoolerFanSpeed; }
  QString waterCoolerPumpLevel() const { return m_waterCoolerPumpLevel; }
  int displayBrightness() const { return m_displayBrightness; }
  bool webcamEnabled() const { return m_webcamEnabled; }
  bool fnLock() const { return m_fnLock; }
  bool monitoringActive() const { return m_monitoringActive; }

public slots:
  void setDisplayBrightness( int brightness );
  void setWebcamEnabled( bool enabled );
  void setFnLock( bool enabled );
  void setMonitoringActive( bool active );
  void setWaterCoolerSupported( bool supported ) { m_waterCoolerSupported = supported; }
  void refreshAll();

signals:
  void metricsUpdated();
  void cpuTempChanged();
  void cpuFrequencyChanged();
  void cpuPowerChanged();
  void gpuTempChanged();
  void gpuFanTempChanged();
  void gpuFrequencyChanged();
  void gpuPowerChanged();
  void iGpuFrequencyChanged();
  void iGpuPowerChanged();
  void iGpuTempChanged();
  void fanSpeedChanged();
  void gpuFanSpeedChanged();
  void cpuFanRpmChanged();
  void gpuFanRpmChanged();
  void dGpuComputeUtilChanged();
  void dGpuMemoryUtilChanged();
  void dGpuPstateChanged();
  void dGpuGrClockOffsetChanged();
  void dGpuMemClockOffsetChanged();
  void cpuLimitsChanged();
  void dGpuLimitsChanged();
  void waterCoolerFanSpeedChanged();
  void waterCoolerPumpLevelChanged();
  void displayBrightnessChanged();
  void webcamEnabledChanged();
  void fnLockChanged();
  void monitoringActiveChanged();

private slots:
  void updateMetrics();

private:
  void resetMetrics();

  std::unique_ptr< UccdClient > m_ownedClient;
  UccdClient *m_client = nullptr;
  QTimer *m_updateTimer;
  QElapsedTimer m_controlsAge;
  bool m_metricsPending = false;
  unsigned m_monitorGeneration = 0;
  unsigned m_controlWriteGen = 0;

  QString m_cpuTemp = "--";
  QString m_cpuFrequency = "--";
  QString m_cpuPower = "--";
  QString m_gpuTemp = "--";
  QString m_gpuFanTemp = "--";
  QString m_gpuFrequency = "--";
  QString m_gpuPower = "--";
  QString m_iGpuFrequency = "--";
  QString m_iGpuPower = "--";
  QString m_iGpuTemp = "--";
  QString m_fanSpeed = "--";
  QString m_gpuFanSpeed = "--";
  int m_cpuFanRpm = -1;
  int m_gpuFanRpm = -1;
  int m_dGpuComputeUtil    = -1;
  int m_dGpuMemoryUtil     = -1;
  int m_dGpuPstate         = -1;
  int m_dGpuGrClockOffset  = std::numeric_limits<int>::min();
  int m_dGpuMemClockOffset = std::numeric_limits<int>::min();
  int m_cpuPl1W = -1;
  int m_cpuPl2W = -1;
  int m_cpuPl4W = -1;
  int m_cpuTccLimitC = -1;
  QString m_cpuPmscMode;
  int m_dGpuCtgpW = -1;
  int m_dGpuDynamicBoostW = -1;
  QString m_waterCoolerFanSpeed = "--";
  QString m_waterCoolerPumpLevel = "--";
  int m_displayBrightness = -1;
  bool m_brightnessPending = false;
  int m_queuedBrightness = -1;
  unsigned m_brightnessRevision = 0;
  bool m_webcamEnabled = true;
  bool m_webcamPending = false;
  std::optional< bool > m_queuedWebcamEnabled;
  unsigned m_webcamRevision = 0;
  bool m_fnLock = false;
  bool m_fnLockPending = false;
  std::optional< bool > m_queuedFnLock;
  unsigned m_fnLockRevision = 0;
  bool m_monitoringActive = false;
  bool m_waterCoolerSupported = true;
};

} // namespace ucc
