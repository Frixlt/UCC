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
#include <QJsonObject>
#include <QDBusInterface>
#include <QDBusConnection>
#include <QDBusPendingCallWatcher>
#include <QDBusReply>
#include <QDBusServiceWatcher>
#include <QVariantList>
#include <string>
#include <memory>
#include <optional>
#include <functional>
#include <vector>
#include <array>
#include <map>

namespace ucc
{

enum class DeviceSupportStatus
{
  Supported,
  Unsupported,
  DaemonUnavailable,
  Timeout
};

struct ResolvedDbusTarget
{
  QString serviceName;
  bool useSession = false;

  QDBusConnection bus() const
  {
    return useSession ? QDBusConnection::sessionBus() : QDBusConnection::systemBus();
  }
};

ResolvedDbusTarget resolveDbusTarget();
int methodTimeoutMs( const QString &method );

/**
 * @brief DBus client for communicating with uccd daemon
 *
 * Provides a Qt6-native interface to all uccd DBus methods.
 */
class UccdClient : public QObject
{
  Q_OBJECT

public:
  /**
   * @brief Construct client connected to system bus
   */
  explicit UccdClient( QObject *parent = nullptr );

  ~UccdClient() override = default;

  // System Information
  static QJsonObject normalizeSystemInfoJson( QJsonObject object );
  std::optional< std::string > getSystemInfoJSON();
  std::optional< bool > isDeviceSupported();
  DeviceSupportStatus checkDeviceSupport( QString *errorDetail = nullptr );
  // One nonblocking read per source, shared by every metric in the GUI refresh.
  void requestMonitoringSnapshot(bool includeControls, std::function<void(QVariantMap)> ready, QObject *context = nullptr, bool includeWaterCooler = true);

  // Profile Management
  std::optional< std::string > getDefaultProfilesJSON();
  std::optional< std::string > getCustomProfilesJSON();
  std::optional< std::string > getActiveProfileJSON();
  std::optional< std::string > getSettingsJSON();
  std::optional< std::string > getPowerState();
  std::optional<std::string> getPowerPolicyJSON();
  bool setPowerDeviceSettingsJSON(const std::string &json);
  bool scanPowerDevices();
  bool setLightbarSettingsJSON(const std::string &json);
  bool triggerLightbarAnimation(bool force=false);
  bool setManualPowerMode(const std::string &mode);
  bool registerPowerRequest(const std::string &name, const std::string &reason, const std::string &mode);
  bool unregisterPowerRequest(const std::string &name);
  bool setBatchStateMap( const std::map< std::string, std::string > &entries );
  bool setActiveProfile( const std::string &profileId );
  QDBusPendingCallWatcher *setActiveProfileAsync(
    const std::string &profileId,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  bool applyProfile( const std::string &profileJSON );
  QDBusPendingCallWatcher *applyProfileAsync(
    const std::string &profileJSON,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *callBoolAsync(
    const QString &method,
    const QVariantList &args,
    QObject *context,
    std::function< void( bool, const QString & ) > callback,
    bool allowEmptyReply = false );
  QDBusPendingCallWatcher *callStringAsync(
    const QString &method,
    const QVariantList &args,
    QObject *context,
    std::function< void( const std::optional< std::string > &, const QString & ) > callback );
  QDBusPendingCallWatcher *setKeyboardBacklightAsync(
    const std::string &config,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setLightbarSettingsJSONAsync(
    const std::string &json,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *triggerLightbarAnimationAsync(
    bool force,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setPowerDeviceSettingsJSONAsync(
    const std::string &json,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *scanPowerDevicesAsync(
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *saveCustomProfileAsync(
    const std::string &profileJSON,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setBatchStateMapAsync(
    const std::map< std::string, std::string > &entries,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setMuxBootModeAsync(
    const std::string &mode,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setManualPowerModeAsync(
    const std::string &mode,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *getModeButtonActionAsync(
    QObject *context,
    std::function< void( const std::optional< std::string > &, const QString & ) > callback );
  QDBusPendingCallWatcher *setModeButtonActionAsync(
    const std::string &action,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *getHotkeyActionsJsonAsync(
    QObject *context,
    std::function< void( const std::optional< std::string > &, const QString & ) > callback );
  QDBusPendingCallWatcher *setHotkeyActionAsync(
    const std::string &key,
    const std::string &action,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setWebcamEnabledAsync(
    bool enabled,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setFnLockAsync(
    bool enabled,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setChargingProfileAsync(
    const std::string &profileDescriptor,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setChargingPriorityAsync(
    const std::string &priorityDescriptor,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setChargeStartThresholdAsync(
    int value,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setChargeEndThresholdAsync(
    int value,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setChargeTypeAsync(
    const std::string &type,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setWaterCoolerAutoControlAsync(
    bool enabled,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setWaterCoolerFanSpeedAsync(
    int dutyCyclePercent,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  QDBusPendingCallWatcher *setWaterCoolerPumpVoltageAsync(
    int voltageCode,
    QObject *context,
    std::function< void( bool, const QString & ) > callback );
  bool saveCustomProfile( const std::string &profileJSON );
  bool deleteCustomProfile( const std::string &profileId );
  std::optional< std::string > getFanProfile( const std::string &fanProfileId );
  std::optional< std::string > getFanProfilesJSON();

  // Display Control
  bool setDisplayBrightness( int brightness );
  void setDisplayBrightnessAsync(int brightness, std::function<void(bool)> ready, QObject *context = nullptr);
  std::optional< int > getDisplayBrightness();

  // CPU Control
  std::optional< std::vector< std::string > > getAvailableCpuGovernors();
  std::optional< std::vector< std::string > > getAvailableEPPs();
  std::optional< int > getCpuCoreCount();

  // Fan Control
  bool setFanProfileCPU( const std::string &pointsJSON );
  bool setFanProfileDGPU( const std::string &pointsJSON );
  bool applyFanProfiles( const std::string &fanProfilesJSON );

  // Power Management
  std::optional< std::vector< int > > getODMPowerLimits();

  // GPU Control
  std::optional< int > getNVIDIAPowerOffset();

  // Device Capability Queries
  std::optional< bool > getWaterCoolerSupported();
  std::optional< bool > getKeyboardBacklightControlSupported();
  std::optional< bool > getHwpDynamicBoostSupported();

  // Keyboard Control
  bool setKeyboardBacklight( const std::string &config );
  std::optional< std::string > getKeyboardBacklightInfo();
  
  // Custom Keyboard Profiles
  std::optional< std::string > getCustomKeyboardProfiles();
  bool saveCustomKeyboardProfile( const std::string &id, const std::string &name, const std::string &json );
  bool deleteCustomKeyboardProfile( const std::string &id );

  // Custom Fan Profiles
  std::optional< std::string > getCustomFanProfiles();

  bool setFnLock( bool enabled );

  // Webcam Control
  bool setWebcamEnabled( bool enabled );


  // System Monitoring
  std::optional< int > getCpuTemperature();
  std::optional< int > getGpuTemperature();
  std::optional< int > getGpuFrequency();
  std::optional< double > getCpuPower();
  std::optional< double > getGpuPower();
  // Extended discrete GPU metrics (NVIDIA, std::nullopt when unavailable; daemon sentinel -999)
  std::optional< int > getDGpuGrClockOffsetMHz();     ///< Graphics-clock offset at current P-state
  std::optional< int > getDGpuMemClockOffsetMHz();    ///< Memory-clock offset at current P-state
  std::optional< int > getFanSpeedRPM();
  std::optional< int > getGpuFanSpeedRPM();
  std::optional< int > getFanSpeedPercent();
  std::optional< int > getGpuFanSpeedPercent();
  // Water cooler readings (if available from daemon)
  std::optional< int > getWaterCoolerFanSpeed();
  std::optional< int > getWaterCoolerPumpLevel();

  // Water cooler control
  bool enableWaterCooler( bool enable );
  std::optional< bool > isWaterCoolerEnabled();
  bool setWaterCoolerAutoControl( bool enabled );
  bool setWaterCoolerFanSpeed( int dutyCyclePercent );
  bool setWaterCoolerPumpVoltage( int voltageCode );   // PumpVoltage enum cast to int
  bool setWaterCoolerLEDColor( int r, int g, int b, int mode );  // RGBState enum cast to int
  bool turnOffWaterCoolerLED();

  // Monitoring history
  std::optional< QByteArray > getMonitorDataSince( qint64 sinceTimestampMs );



  // Connection status
  bool isConnected() const;

signals:
  void profileChanged( const QString &profileId,
                       const QString &keyboardProfileId,
                       const QString &fanProfileId );
  void powerStateChanged( const QString &state );
  void powerPolicyChanged(const QString &json);
  void powerDeviceStatusChanged(const QString &json);
  void lightbarSettingsChanged(const QString &json);
  void modeReapplyPendingChanged( bool pending );
  void waterCoolerStatusChanged( const QString &status );
  void connectionStatusChanged( bool connected );

private slots:
  void onProfileChangedSignal( const QString &profileId,
                               const QString &keyboardProfileId,
                               const QString &fanProfileId );
  void onPowerStateChangedSignal( const QString &state );
  void onServiceRegistered( const QString &service );
  void onServiceUnregistered( const QString &service );
  void onServiceOwnerChanged( const QString &service, const QString &oldOwner, const QString &newOwner );

private:
  void connectToDaemon();          ///< Track daemon availability and subscribe to D-Bus signals without Introspect
  void subscribeDbusSignals();     ///< Connect D-Bus signals (idempotent via m_dbusSignalsSubscribed)
  QDBusConnection currentBus() const;
  QDBusInterface *ensureInterface() const;

  mutable std::unique_ptr< QDBusInterface > m_interface;
  QDBusServiceWatcher *m_serviceWatcher = nullptr;
  QString m_destination;
  bool m_useSessionBus = false;
  bool m_connected = false;
  std::array< bool, 7 > m_dbusSignalsSubscribed = { false, false, false, false, false, false, false };

  QDBusPendingCallWatcher *callBoolAsyncImpl(
    const QString &method,
    const QVariantList &args,
    QObject *context,
    std::function< void( bool, const QString & ) > callback,
    bool allowEmptyReply,
    const QString &rejectMessage );

  // Helper for DBus calls
  template< typename T, typename... Args >
  std::optional< T > callMethod( const QString &method, const Args &...args ) const;

  template< typename... Args >
  bool callVoidMethod( const QString &method, const Args &...args ) const;
};

} // namespace ucc
