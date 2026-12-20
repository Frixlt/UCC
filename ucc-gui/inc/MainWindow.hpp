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

#include <QMainWindow>
#include <QCloseEvent>
#include <QDBusPendingCallWatcher>
#include <QPointer>
#include <QSet>
#include <QStatusBar>
#include <QComboBox>
#include <QLabel>
#include <QSlider>
#include <QCheckBox>
#include <QTabWidget>
#include <QPushButton>
#include <QTextEdit>
#include <QSpinBox>
#include <QListWidget>
#include "CpuCoreSelectionWidget.hpp"
#include <QLineEdit>
#include <QtWidgets/QTableWidget>
#include <memory>
#include "ProfileManager.hpp"
#include "SystemMonitor.hpp"
#include "../libucc-dbus/UccdClient.hpp"
#include "FanCurveEditorWidget.hpp"
#include "PumpCurveEditorWidget.hpp"
#include "KeyboardVisualizerWidget.hpp"
#include "DashboardTab.hpp"
#include "FanControlTab.hpp"
#include "AsyncOpSlot.hpp"
#include "MonitorTab.hpp"

class TestGuiMemoryLifetime;
class TestRepro1d07126Gui;

namespace ucc
{
  class FluentEntrance;
  /**
   * @brief Main application window with C++ Qt widgets
   */
  class MainWindow : public QMainWindow
  {
    Q_OBJECT

  public:
    explicit MainWindow( QWidget *parent = nullptr );
    ~MainWindow() override;
    SystemMonitor *systemMonitor() const { return m_systemMonitor.get(); }

  protected:
    void showEvent(QShowEvent *event) override;
    void hideEvent(QHideEvent *event) override;
    void changeEvent(QEvent *event) override;
    void closeEvent(QCloseEvent *event) override;

  private:
    void updateMonitoringActivity();

  private slots:
    // Status bar slots
    void updateConnectionStatusLabel();
    void onPrepareForSleep( bool goingToSleep );

    // Profile page slots
    void onProfileIndexChanged( int index );
    void onAllProfilesChanged();
    void onActiveProfileIndexChanged();
    void onCustomKeyboardProfilesChanged();
    void onBrightnessSliderChanged( int value );
    void onCpuCoresChanged( int value );
    void onMaxFrequencyChanged( int value );
    void onCtgpSliderChanged( int value );
    void onCpuMaxTempChanged( int value );
    void onODMPowerLimit1Changed( int value );
    void onODMPowerLimit2Changed( int value );
    void onODMPowerLimit3Changed( int value );
    void onApplyClicked();
    void onSaveClicked();
    void onApplyFanProfilesClicked();
    void onSaveFanProfilesClicked();
    void onCopyProfileClicked();
    void onRemoveProfileClicked();
    void onRemoveFanProfileClicked();
    void onPumpPointsChanged(const QVector<PumpCurveEditorWidget::Point>& points);
    void onFanProfileChanged(const QString& fanProfileId);
    void onCopyFanProfileClicked();

    // Dashboard page slots
    void onTabChanged( int index );
    void updateKeyboardAppearanceLabels( bool updateColor = true );
    void onKeyboardBrightnessChanged( int value );
    void onKeyboardColorClicked();
    void onKeyboardVisualizerColorsChanged();
    void onKeyboardProfileChanged(const QString& profileId);
    void onCopyKeyboardProfileClicked();
    void onSaveKeyboardProfileClicked();
    void onRemoveKeyboardProfileClicked();
    void reloadKeyboardProfiles();
    void updateKeyboardProfileButtonStates();
    void onProfileComboRenamed();
    void onKeyboardProfileComboRenamed();

  private:
    void setupUI();
    void setupProfilesPage();
    void setupLightingPage();
    void setupKeyboardBacklightPage();
    void refreshKeyboardBacklightCapabilitiesAsync();
    void applyKeyboardBacklightInfo( const QString &infoJson );
    void connectKeyboardHardwareSignals();
    void refreshKeyboardLightingState( bool force = false );
    void connectKeyboardBacklightPageWidgets();
    void syncKeyboardVisualizerLayout();
    void saveFanPoints();
    void connectSignals();
    void populateGovernorCombo();
    void populateEppCombo();

    // Update fan profile combo from daemon and custom store
    void reloadFanProfiles( bool notifyCurrent = true );

    // Slot: called when DBus connection status changes
    void onUccdConnectionChanged( bool connected );
    void resetAllAsyncOps( bool includePowerMode = true );
    void loadProfileDetails( const QString &profileId );
    void updateKeyboardEditorFromProfile( const QString &keyboardProfileId );
    void updateFanEditorFromProfile( const QString &fanProfileId );
    QString buildProfileJSON() const;
    void markChanged();
    void updateButtonStates();
    bool isFanMutationBusy() const;
    void setupFanControlTab();
    void connectFanControlTab();
    void updateProfileEditingWidgets( bool isCustom );
    void fetchStartupCapabilities();
    void rebuildRefreshRateCombo( int selectedHz = 0 );
    void applyWaterCoolerSupported( bool supported );
    void applyHwpDynamicBoostSupported( bool supported );
    void applyTccCapabilities( bool supported, int minC, int maxC );
    bool hasValidCtgpRange( int &defaultPower, int &maxPower ) const;
    void updateCtgpVisibility();
    void updateFanCrosshairs();
    void updateExperimentalLockState();
    void promptExperimentalRisks();
    void refreshMuxState();
    void applyMuxStateJson( const QJsonObject &obj );
    void applyMuxBootMode();
    void refreshModeButtonAction();
    void refreshLightbarPowerLimit();
    void applyLightbarPowerLimit( int percent );
    void applyHotkeyAction( const QString &key );
    Q_INVOKABLE void updateSidebarConnectionStatus( bool connected );

    /** Parse a numeric value from a SystemMonitor formatted string (e.g. "65 degC" -> 65). */
    static std::optional< double > parseMonitorValue( const QString &str );

    std::unique_ptr< UccdClient > m_UccdClient;
    std::unique_ptr< ProfileManager > m_profileManager;
    std::unique_ptr< SystemMonitor > m_systemMonitor;

    // Tab widget
    QTabWidget *m_tabs = nullptr;
    QTabWidget *m_lightingTabs = nullptr;
    QWidget *m_experimentalPage = nullptr;
    QWidget *m_experimentalOptionsCard = nullptr;
    QPushButton *m_experimentalUnlockButton = nullptr;
    QLabel *m_muxActiveGpuLabel = nullptr;
    QComboBox *m_muxBootModeCombo = nullptr;
    QPushButton *m_muxReloadButton = nullptr;
    QPushButton *m_muxApplyButton = nullptr;
    QLabel *m_muxStatusLabel = nullptr;
    QWidget *m_modeButtonCard = nullptr;
    QHash< QString, QComboBox * > m_hotkeyActionCombos;
    QHash< QString, QString > m_lastHotkeyActions;
    QLabel *m_modeButtonStatusLabel = nullptr;
    AsyncOpSlot m_modeButtonOp;
    QSet< QString > m_syncedHotkeyKeys;
    QWidget *m_lightbarPowerLimitCard = nullptr;
    QSlider *m_lightbarPowerLimitSlider = nullptr;
    QLabel *m_lightbarPowerLimitValueLabel = nullptr;
    QLabel *m_lightbarPowerLimitStatusLabel = nullptr;
    AsyncOpSlot m_lightbarPowerLimitOp;
    int m_lastLightbarPowerLimit = 39;
    bool m_experimentalRisksAccepted = false;
    QPointer< QDialog > m_experimentalRiskDialog;
    bool m_experimentalPromptOpen = false;
    bool m_muxAvailable = false;
    bool m_muxSupportsDds = true;
    bool m_muxWritable = true;
    AsyncOpSlot m_muxOp;
    QString m_lastMuxBootMode;
    QPushButton *m_aboutNavButton = nullptr;
    FluentEntrance *m_entrance = nullptr;

    // Dashboard tab
    DashboardTab *m_dashboardTab = nullptr;

    // Monitor tab
    MonitorTab *m_monitorTab = nullptr;

    // Profiles widgets
    QComboBox *m_profileCombo = nullptr;
    int m_selectedProfileIndex = -1;
    QPushButton *m_applyButton = nullptr;
    QPushButton *m_saveButton = nullptr;
    QPushButton *m_copyProfileButton = nullptr;
    QPushButton *m_removeProfileButton = nullptr;
    QTextEdit *m_descriptionEdit = nullptr;
    QPushButton *m_mainsButton = nullptr;
    QPushButton *m_typeCButton = nullptr;
    QPushButton *m_batteryButton = nullptr;
    QPushButton *m_waterCoolerButton = nullptr;

    // Display and lid lighting controls
    QCheckBox *m_setBrightnessCheckBox = nullptr;
    QComboBox *m_profileRefreshRate = nullptr;
    QSlider *m_brightnessSlider = nullptr;
    QLabel *m_brightnessValueLabel = nullptr;
    QComboBox *m_profileKeyboardProfileCombo = nullptr;
    QCheckBox *m_profileLidOffKbd = nullptr;
    QCheckBox *m_profileLidOffWcLed = nullptr;
    QComboBox *m_profileLidCloseAction = nullptr;
    QVector<int> m_supportedRefreshRates;

    // Charging profile (per-profile firmware-level mode)

    // Fan control widgets (profile page)
    QCheckBox *m_sameFanSpeedCheckBox = nullptr;
    QLabel *m_autoWaterControlLabel = nullptr;
    QCheckBox *m_autoWaterControlCheckBox = nullptr;
    QComboBox *m_profileFanProfileCombo = nullptr;

    // Fan control tab (owns editors, combo, buttons, water cooler hw controls)
    FanControlTab *m_fanControlTab = nullptr;

    // GPU power (cTGP) slider on Profiles page
    QLabel *m_ctgpHeader = nullptr;
    QSlider *m_ctgpSlider = nullptr;
    QLabel *m_ctgpValueLabel = nullptr;
    QLabel *m_ctgpLabel = nullptr;
    QWidget *m_ctgpWidget = nullptr;

    // CPU frequency control widgets
    QSlider *m_cpuCoresSlider = nullptr;
    CpuCoreSelectionWidget* m_cpuCoreSelection = nullptr;
    QLabel *m_cpuCoresValue = nullptr;
    QComboBox *m_governorCombo = nullptr;
    QComboBox *m_eppCombo = nullptr;
    QSlider *m_minFrequencySlider = nullptr;
    QLabel *m_minFrequencyValue = nullptr;
    QSlider *m_maxFrequencySlider = nullptr;
    QLabel *m_maxFrequencyValue = nullptr;
    QCheckBox *m_hwpDynamicBoostCheckBox = nullptr;
    QLabel *m_hwpDynamicBoostLabel = nullptr;
    QLabel *m_cpuMaxTempLabel = nullptr;
    QWidget *m_cpuMaxTempRow = nullptr;
    QCheckBox *m_cpuMaxTempCheckBox = nullptr;
    QSlider *m_cpuMaxTempSlider = nullptr;
    QLabel *m_cpuMaxTempValue = nullptr;
    int m_cpuMinFreqKHz = 400000;   // hardware min frequency in kHz
    int m_cpuMaxFreqKHz = 6000000;  // hardware max frequency in kHz
    // ODM Power Limit (TDP) widgets
    QSlider *m_odmPowerLimit1Slider = nullptr;
    QLabel *m_odmPowerLimit1Value = nullptr;
    QSlider *m_odmPowerLimit2Slider = nullptr;
    QLabel *m_odmPowerLimit2Value = nullptr;
    QSlider *m_odmPowerLimit3Slider = nullptr;
    QLabel *m_odmPowerLimit3Value = nullptr;

    // Sidebar device label & async system info cache
    QLabel *m_sidebarDeviceLabel = nullptr;
    QString m_boardName;
    QString m_laptopModel;

    // Keyboard backlight widgets
    QWidget *m_keyboardWidget = nullptr;
    QLabel *m_keyboardStatusLabel = nullptr;
    bool m_keyboardBacklightInitialized = false;
    bool m_keyboardHardwareSignalsConnected = false;
    quint64 m_kbInfoReadGen = 0;
    quint64 m_governorReadGen = 0;
    quint64 m_eppReadGen = 0;
    quint64 m_wcEnableReadGen = 0;
    quint64 m_wcAutoControlReadGen = 0;
    QSlider *m_keyboardBrightnessSlider = nullptr;
    QLabel *m_keyboardBrightnessValueLabel = nullptr;
    QPushButton *m_keyboardColorButton = nullptr;
    KeyboardVisualizerWidget *m_keyboardVisualizer = nullptr;
    QVBoxLayout *m_keyboardLightingLayout = nullptr;
    int m_keyboardZones = 0;
    int m_keyboardMaxBrightness = 255;
    QJsonArray m_keyboardLedIds;
    bool m_keyboardHardwareCalibrated = false;
    bool m_keyboardCalibrated = false;

    // Keyboard profile widgets
    QComboBox *m_keyboardProfileCombo = nullptr;
    QPushButton *m_copyKeyboardProfileButton = nullptr;
    QPushButton *m_saveKeyboardProfileButton = nullptr;
    QPushButton *m_removeKeyboardProfileButton = nullptr;

    // Keyboard color widgets
    QLabel *m_keyboardColorLabel = nullptr;
    QColor m_singleZoneKeyboardColor = Qt::white;

    // Change tracking
    bool m_profileChanged = false;
    quint64 m_profileDirtyGen = 0;
    QString m_currentLoadedProfile;
    bool m_loadedProfileWaterCoolerEnabled = true;
    QString m_currentFanProfile;
    bool m_loadedFanProfileHasWaterCooler = false;
    AsyncOpSlot m_saveOp;
    bool m_keyboardProfileDirty = false;
    AsyncOpSlot m_keyboardMutationOp;
    bool m_closing = false;
    bool m_resumingFromSleep = false;
    QPointer<QDBusPendingCallWatcher> m_pendingApplyWatcher;
    AsyncOpSlot m_applyOp;
    QPointer<QDBusPendingCallWatcher> m_pendingFanApplyWatcher;
    AsyncOpSlot m_fanApplyOp;
    AsyncOpSlot m_fanMutationOp;
    AsyncOpSlot m_fanProfileLoadOp;
    bool m_initializing = true;  // true during constructor, prevents hardware writes

    // Device capability flags (queried from daemon at startup)
    bool m_waterCoolerSupported = false;
    bool m_cTGPAdjustmentSupported = false;
    bool m_nvidiaPowerCtrlAvailable = false;
    bool m_hwpDynamicBoostSupported = false;
    bool m_tccSupported = false;
    int m_tccMinC = 80;
    int m_tccMaxC = 105;
    int m_gpuDefaultPowerLimit = 0;  // Default GPU power limit in watts, queried from daemon
    int m_gpuMaxPowerLimit = 0;      // Max GPU power limit in watts, queried from daemon
    bool m_systemInfoLoaded = false;
    bool m_cpuCoreCountLoaded = false;
    bool m_cpuFreqLimitsLoaded = false;
    bool m_lidDefaultsLoaded = false;
    bool m_capabilitiesInFlight = false;
    bool m_cachedDefaultLidOffKbd = true;
    bool m_cachedDefaultLidOffWcLed = false;
    quint64 m_profileLoadGen = 0;
    quint64 m_capabilitiesGen = 0;
    quint64 m_keyboardLightingGen = 0;
    AsyncOpSlot m_powerModeOp;

    // Statusbar connection indicator
    QLabel *m_connectionLabel = nullptr;
    QLabel *m_sidebarConnectionLabel = nullptr;
    QLabel *m_sidebarConnectionIndicator = nullptr;
    QTimer *m_resumeGraceTimer = nullptr;

    // Statusbar water-cooler status indicator (shown only when water-cooler is supported)
    QLabel *m_waterCoolerStatusBarLabel = nullptr;

    friend class ::TestGuiMemoryLifetime;
    friend class ::TestRepro1d07126Gui;
  };
}
