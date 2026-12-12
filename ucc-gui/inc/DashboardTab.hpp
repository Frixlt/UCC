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

#include <QWidget>
#include <QCheckBox>
#include <QFrame>
#include <QLabel>
#include <QPushButton>
#include <QVBoxLayout>
#include <QHBoxLayout>
#include <QGridLayout>
#include <QTimer>
#include <QComboBox>
#include <QJsonObject>

#include "AsyncOpSlot.hpp"

class TestV1GuiFeatures;

namespace ucc
{
  class SystemMonitor;
  class ProfileManager;
  class UccdClient;


  /**
   * @brief Dashboard tab widget for system monitoring
   */
  class DashboardTab : public QWidget
  {
    Q_OBJECT
    friend class ::TestV1GuiFeatures;

  public:
    explicit DashboardTab( SystemMonitor *systemMonitor, ProfileManager *profileManager, bool waterCoolerSupported,
                          const QString &laptopModel = {},
                          const QString &cpuModel = {},
                          const QString &dGpuModel = {},
                          const QString &iGpuModel = {},
                          QWidget *parent = nullptr );
    ~DashboardTab() override = default;

    /** Update the water-cooler enable checkbox without re-triggering signals. */
    void setWaterCoolerEnabled( bool enabled );
    bool isWaterCoolerEnabled() const { return m_waterCoolerEnableCheckBox ? m_waterCoolerEnableCheckBox->isChecked() : false; }

    /** Trigger an immediate water-cooler status query and emit waterCoolerStatusChanged. */
    void refreshWaterCoolerStatus();
    void refreshDriverHealth();
    void setActive( bool active );
    void setWaterCoolerSupported( bool supported );
    void setDriverHealth(const QJsonObject &status);
    void setSystemInfo( const QString &cpuModel, const QString &dGpuModel, const QString &iGpuModel );

    static QString formatCpuLimitsSummary( int pl1W, int pl2W, int pl4W, int tccLimitC, const QString &pmscMode );
    static QString formatDGpuLimitsSummary( int ctgpW, int dynamicBoostW );

  public slots:
    void setWaterCoolerEnableBusy( bool busy );

  signals:
    void waterCoolerManualChanged(bool automatic, const QString &message);
    void waterCoolerEnableChanged( bool enabled );
    void waterCoolerEnableSynced( bool enabled );
    /** Emitted whenever the water-cooler status changes (rich-text, e.g. for the status bar). */
    void waterCoolerStatusChanged( const QString &richText );

  protected:
  void showEvent( QShowEvent *event ) override;
  void hideEvent( QHideEvent *event ) override;

private slots:
    void onCpuTempChanged();
    void onCpuFrequencyChanged();
    void onCpuPowerChanged();
    void onGpuTempChanged();
    void onGpuFrequencyChanged();
    void onGpuPowerChanged();
    void onIGpuFrequencyChanged();
    void onIGpuPowerChanged();
    void onIGpuTempChanged();
    void onFanSpeedChanged();
    void onGpuFanSpeedChanged();
    void onCpuFanRpmChanged();
    void onGpuFanRpmChanged();
    void onDGpuComputeUtilChanged();
    void onDGpuMemoryUtilChanged();
    void onDGpuPstateChanged();
    void onDGpuClockOffsetsChanged();
    void onCpuLimitsChanged();
    void onDGpuLimitsChanged();
    void onConnectionStatusChanged( bool connected );

  private:
    void setupUI();
    void connectSignals();
    void updateActiveProfileLabel();
    void updateWaterCoolerStatus();
    void refreshWaterCoolerStatus(bool forceRefresh);
    void updateWaterCoolerPolling();
    void switchGpuView( bool showIGpu );
    void updateGpuSwitchVisibility();
    void updateDGpuExtraRowVisibility();

    SystemMonitor *m_systemMonitor;
    ProfileManager *m_profileManager;
    UccdClient *m_uccdClient = nullptr;
    // DBus interface for water cooler status
    AsyncOpSlot m_waterCoolerReadOp;
    QTimer *m_waterCoolerPollTimer = nullptr;

    AsyncOpSlot m_driverHealthOp;
    QTimer *m_driverHealthTimer = nullptr;
    QLabel *m_driverHealthBanner = nullptr;

    // Dashboard widgets
    QLabel *m_activeProfileLabel = nullptr;
    QLabel *m_waterCoolerStatusLabel = nullptr;
    QLabel *m_cpuTempLabel = nullptr;
    QLabel *m_cpuFrequencyLabel = nullptr;
    QLabel *m_gpuTempLabel = nullptr;
    QLabel *m_gpuFrequencyLabel = nullptr;
    QLabel *m_fanSpeedLabel = nullptr;
    QLabel *m_fanRpmLabel = nullptr;
    QLabel *m_gpuFanSpeedLabel = nullptr;
    QLabel *m_gpuFanRpmLabel = nullptr;
    QLabel *m_cpuPowerLabel = nullptr;
    QLabel *m_gpuPowerLabel = nullptr;
    QLabel *m_iGpuTempLabel = nullptr;
    QLabel *m_iGpuFanSpeedLabel = nullptr;
    QLabel *m_iGpuFrequencyLabel = nullptr;
    QLabel *m_iGpuPowerLabel = nullptr;
    // Extended dGPU metrics (second row, NVIDIA-only)
    QLabel *m_gpuComputeUtilLabel = nullptr;
    QLabel *m_gpuMemoryUtilLabel  = nullptr;
    QLabel *m_gpuPstateLabel      = nullptr;
    QLabel *m_gpuClockOffsetLabel = nullptr;
    QWidget *m_dGpuExtraRow  = nullptr;
    QFrame  *m_dGpuExtraHSep = nullptr;
    QWidget *m_gpuNvmlMetricsWidget = nullptr;
    QFrame  *m_gpuPowerLimitsDivider = nullptr;
    QWidget *m_gpuPowerLimitsContainer = nullptr;
    QWidget *m_cpuLimitsSpacer = nullptr;
    QWidget *m_cpuLimitsRow = nullptr;
    QLabel  *m_cpuLimitsLabel = nullptr;
    QLabel  *m_gpuPowerLimitsLabel = nullptr;
    QComboBox *m_waterCoolerFanSelector = nullptr;
    QComboBox *m_waterCoolerPumpSelector = nullptr;
    bool m_previewFanEdited = false;
    bool m_previewPumpEdited = false;
    AsyncOpSlot m_wcFanWriteOp;
    AsyncOpSlot m_wcPumpWriteOp;
    AsyncOpSlot m_waterCoolerEnableOp;
    QString m_lastEmittedWaterCoolerStatus;
    bool m_wcEnableBusy = false;
    bool m_waterCoolerAutoControl = true;
    bool m_waterCoolerConnected = false;
    QGridLayout *m_waterCoolerGrid = nullptr;
    QLabel *m_waterCoolerHeader = nullptr;
    QWidget *m_waterCoolerCard = nullptr;
    QCheckBox *m_waterCoolerEnableCheckBox = nullptr;

    bool m_waterCoolerSupported = false;

    // System hardware info strings
    QLabel *m_cpuModelLabel = nullptr;
    QString m_cpuModel;
    QString m_dGpuModel;
    QString m_iGpuModel;

    // GPU section header label (updated when toggling dGPU / iGPU)
    QLabel *m_gpuHeaderLabel = nullptr;

    // GPU view toggle (dGPU / iGPU)
    QPushButton *m_gpuToggleButton = nullptr;
    QWidget *m_dGpuGaugeContainer = nullptr;
    QWidget *m_iGpuGaugeContainer = nullptr;
    bool m_showingIGpu = false;
    bool m_hasDGpuData = false;
    bool m_hasIGpuData = false;

  };
}