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
#include <QComboBox>
#include <QPushButton>
#include <QCheckBox>
#include <QSlider>
#include <QLabel>
#include <QTabWidget>
#include <QVBoxLayout>
#include <QTimer>

#include "FanCurveEditorWidget.hpp"
#include "PumpCurveEditorWidget.hpp"
#include "CommonTypes.hpp"
#include "../../libucc-dbus/UccdClient.hpp"
#include "AsyncOpSlot.hpp"
#include "ProfileManager.hpp"

namespace ucc
{

/**
 * @brief Fan control tab widget.
 *
 * Contains the fan profile selection bar, two sub-tabs
 * ("System CPU/GPU" and "Water Cooler"), all fan curve editors,
 * the pump voltage curve editor and the hardware water-cooler
 * controls (enable, pump manual, LED, colour).
 */
class FanControlTab : public QWidget
{
  Q_OBJECT

public:
  explicit FanControlTab( UccdClient *client,
                          ProfileManager *profileManager,
                          bool waterCoolerSupported,
                          QWidget *parent = nullptr );
  ~FanControlTab() override;

  // Accessors used by MainWindow
  QComboBox *fanProfileCombo() const { return m_fanProfileCombo; }
  const QStringList &builtinFanProfiles() const { return m_builtinFanProfiles; }

  FanCurveEditorWidget *cpuEditor()  const { return m_cpuFanCurveEditor; }
  FanCurveEditorWidget *gpuEditor()  const { return m_gpuFanCurveEditor; }
  FanCurveEditorWidget *wcFanEditor() const { return m_waterCoolerFanCurveEditor; }
  PumpCurveEditorWidget *pumpEditor() const { return m_pumpCurveEditor; }

  QPushButton *applyButton()  const { return m_applyFanProfilesButton; }
  QPushButton *saveButton()   const { return m_saveFanProfilesButton; }
  QPushButton *copyButton()   const { return m_copyFanProfileButton; }
  QPushButton *removeButton() const { return m_removeFanProfileButton; }

  /** Update the water-cooler enable checkbox without re-triggering signals. */
  void setWaterCoolerEnabled( bool enabled );
  void sendWaterCoolerEnable( bool enabled );
  bool isWaterCoolerEnabled() const;
  bool isWaterCoolerEnableBusy() const { return m_wcEnableOp.busy; }
  bool lastAppliedWaterCoolerEnabled() const { return m_lastAppliedWcEnabled; }
  static int dbusLedModeForState( RGBState state );

  /** Update water cooler manual control state based on auto control setting. */
  void setWaterCoolerAutoControl( bool autoControl );

  /** Start/stop water cooler polling based on enable state. */
  void updateWaterCoolerPolling();

  QString currentFanProfile() const { return m_currentFanProfile; }
  void setCurrentFanProfile( const QString &name ) { m_currentFanProfile = name; }

  /** Reload combo items from daemon + custom store. */
  void reloadFanProfiles();

  /** Switch between air Cooler Settings (false) and Watercool Settings (true) filtering. */
  void setWaterCoolerMode( bool wcMode );
  bool isWaterCoolerMode() const { return m_waterCoolerMode; }
  void setWaterCoolerSupported( bool supported );

  /** Update button enable states. */
  void updateButtonStates( bool uccdConnected );
  bool isRenameBusy() const { return m_renameOp.busy; }
  void setMutationBusy( bool busy );
  void resetAllAsyncOpsOnDisconnect();

  /** Set editor editability. */
  void setEditorsEditable( bool editable );

signals:
  void waterCoolerManualChanged(bool automatic, const QString &message);
  void applyRequested();
  void saveRequested();
  void copyRequested();
  void removeRequested();
  void fanProfileChanged( const QString &fanProfileId );
  void fanProfileRenamed( const QString &oldName, const QString &newName );
  void renameBusyChanged( bool busy );
  void cpuPointsChanged( const QVector<FanCurveEditorWidget::Point> &points );
  void gpuPointsChanged( const QVector<FanCurveEditorWidget::Point> &points );
  void wcFanPointsChanged( const QVector<FanCurveEditorWidget::Point> &points );
  void pumpPointsChanged( const QVector<PumpCurveEditorWidget::Point> &points );
  void waterCoolerEnableChanged( bool enabled );
  void waterCoolerEnableBusyChanged( bool busy );

protected:
  void showEvent( QShowEvent *event ) override;
  void hideEvent( QHideEvent *event ) override;

private slots:
  // Water cooler hardware slots
  void onWaterCoolerEnableToggled( bool enabled );
  void onConnectionStatusChanged( bool connected );
  void onConnected();
  void onDisconnected();
  void onPumpVoltageChanged( int index );
  void onFanSpeedChanged( int speed );
  void onLEDOnOffChanged( bool enabled );
  void onLEDModeChanged( int index );
  void onColorPickerClicked();
  void onFanProfileComboRenamed();

private:
  void setupUI();
  void connectSignals();
  void updateColorButtonState();
  void updateManualControlState();
  void pollWaterCoolerStatus();

  UccdClient *m_uccdClient;
  ProfileManager *m_profileManager;

  // Fan profile selection bar
  QComboBox *m_fanProfileCombo = nullptr;
  QPushButton *m_applyFanProfilesButton = nullptr;
  QPushButton *m_saveFanProfilesButton = nullptr;
  QPushButton *m_copyFanProfileButton = nullptr;
  QPushButton *m_removeFanProfileButton = nullptr;
  QStringList m_builtinFanProfiles;
  QString m_currentFanProfile;

  // Fan curve editors
  FanCurveEditorWidget *m_cpuFanCurveEditor = nullptr;
  FanCurveEditorWidget *m_gpuFanCurveEditor = nullptr;
  FanCurveEditorWidget *m_waterCoolerFanCurveEditor = nullptr;
  PumpCurveEditorWidget *m_pumpCurveEditor = nullptr;

  // Water cooler hardware controls (moved from HardwareTab)
  QTabWidget *m_subTabs = nullptr;
  bool isWaterCoolerSubTabActive() const { return !m_subTabs || m_subTabs->currentIndex() == 1; }
  QTimer *m_waterCoolerPollTimer = nullptr;
  bool m_isWcConnected = false;
  QCheckBox *m_waterCoolerEnableCheckBox = nullptr;
  QComboBox *m_pumpVoltageCombo = nullptr;
  QCheckBox *m_ledOnOffCheckBox = nullptr;
  QPushButton *m_colorPickerButton = nullptr;
  QComboBox *m_ledModeCombo = nullptr;
  QSlider *m_fanSpeedSlider = nullptr;
  int m_currentRed = 255;
  int m_currentGreen = 0;
  int m_currentBlue = 0;

  bool m_autoControl = true;
  AsyncOpSlot m_waterCoolerReadOp;
  bool m_waterCoolerSupported = false;
  bool m_waterCoolerMode = false;

  AsyncOpSlot m_wcEnableOp;
  bool m_lastAppliedWcEnabled = WATER_COOLER_INITIAL_STATE;
  AsyncOpSlot m_wcPumpOp;
  int m_lastAppliedPumpIndex = 0;
  AsyncOpSlot m_wcFanOp;
  int m_lastAppliedFanSpeed = 0;
  AsyncOpSlot m_wcLedOp;
  bool m_lastAppliedLedEnabled = true;
  int m_lastAppliedLedModeIndex = 0;
  AsyncOpSlot m_renameOp;
  bool m_mutationBusy = false;
};

} // namespace ucc
