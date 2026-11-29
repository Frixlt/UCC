#include "PreviewMode.hpp"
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

#include "UccdClient.hpp"
#include <QDBusMessage>
#include <QDBusError>
#include <QDBusPendingCallWatcher>
#include <QDBusPendingReply>
#include <QDBusArgument>
#include <QDBusConnectionInterface>
#include <QDBusError>
#include <QDBusPendingCall>
#include <QDBusPendingReply>
#include <QDebug>
#include <QJsonDocument>
#include <QJsonObject>
#include <QJsonArray>
#include <QDateTime>
#include <QThread>
#include <QFile>
#include <QPointer>
#include <QVariantMap>
#include "AsyncRead.hpp"

namespace ucc
{

static int methodTimeoutMs( const QString &method )
{
  // Polkit-gated Control and ManageHardware setters can wait up to 30 s for an
  // interactive authentication dialog; give them a 35 s D-Bus timeout so they
  // do not time out prematurely.
  if ( method == QLatin1String( "ApplyProfile" ) ||
       method == QLatin1String( "SaveCustomProfile" ) ||
       method == QLatin1String( "DeleteCustomProfile" ) ||
       method == QLatin1String( "SaveCustomFanProfile" ) ||
       method == QLatin1String( "DeleteCustomFanProfile" ) ||
       method == QLatin1String( "SaveCustomKeyboardProfile" ) ||
       method == QLatin1String( "DeleteCustomKeyboardProfile" ) ||
       method == QLatin1String( "RevertFanProfiles" ) ||
       method == QLatin1String( "SetBatchStateMap" ) ||
       method == QLatin1String( "SetStateMap" ) ||
       method == QLatin1String( "SetActiveProfile" ) ||
       method == QLatin1String( "SetTempProfile" ) ||
       method == QLatin1String( "ApplyFanProfiles" ) ||
       method == QLatin1String( "SetFanProfile" ) ||
       method == QLatin1String( "SetFanProfileCPU" ) ||
       method == QLatin1String( "SetFanProfileDGPU" ) ||
       method == QLatin1String( "SetKeyboardBacklightStatesJSON" ) ||
       method == QLatin1String( "SetLightbarSettingsJSON" ) ||
       method == QLatin1String( "TriggerLightbarAnimation" ) ||
       method == QLatin1String( "SetPowerDeviceSettingsJSON" ) ||
       method == QLatin1String( "ScanPowerDevices" ) ||
       method == QLatin1String( "SetMuxBootMode" ) ||
       method == QLatin1String( "SetManualPowerMode" ) ||
       method == QLatin1String( "RegisterPowerRequest" ) ||
       method == QLatin1String( "UnregisterPowerRequest" ) ||
       method == QLatin1String( "SetChargingProfile" ) ||
       method == QLatin1String( "SetChargingPriority" ) ||
       method == QLatin1String( "SetChargeStartThreshold" ) ||
       method == QLatin1String( "SetChargeEndThreshold" ) ||
       method == QLatin1String( "SetChargeType" ) ||
       method == QLatin1String( "SetNVIDIAPowerOffset" ) ||
       method == QLatin1String( "SetWaterCoolerPumpVoltage" ) ||
       method == QLatin1String( "SetWaterCoolerAutoControl" ) ||
       method == QLatin1String( "SetWaterCoolerFanSpeed" ) ||
       method == QLatin1String( "SetWaterCoolerLEDColor" ) ||
       method == QLatin1String( "TurnOffWaterCoolerLED" ) ||
       method == QLatin1String( "EnableWaterCooler" ) ||
       method == QLatin1String( "SetDisplayRefreshRate" ) ||
       method == QLatin1String( "SetWebcam" ) ||
       method == QLatin1String( "SetFnLockStatus" ) ||
       method == QLatin1String( "SetModeButtonAction" ) ||
       method == QLatin1String( "SetHotkeyAction" ) ||
       method == QLatin1String( "SetMonitorHistoryHorizon" ) ||
       method == QLatin1String( "SetDisplayBrightness" ) ||
       method == QLatin1String( "SetDGpuD0Metrics" ) ||
       method == QLatin1String( "SetSensorDataCollectionStatus" ) ||
       method == QLatin1String( "TurnOffWaterCoolerFan" ) ||
       method == QLatin1String( "TurnOffWaterCoolerPump" ) ||
       method == QLatin1String( "ConsumeModeReapplyPending" ) ||
       method == QLatin1String( "AddCustomProfile" ) ||
       method == QLatin1String( "UpdateCustomProfile" ) ||
       method == QLatin1String( "ExecuteActionJSON" ) )
    return 35000;
  if ( method.startsWith( QLatin1String( "Set" ) ) ||
       method.startsWith( QLatin1String( "Enable" ) ) ||
       method.startsWith( QLatin1String( "Turn" ) ) ||
       method.startsWith( QLatin1String( "Reset" ) ) ||
       method.startsWith( QLatin1String( "Trigger" ) ) ||
       method.startsWith( QLatin1String( "Scan" ) ) ||
       method.startsWith( QLatin1String( "Register" ) ) ||
       method.startsWith( QLatin1String( "Unregister" ) ) )
    return 5000;
  return 1500;
}

void UccdClient::requestMonitoringSnapshot(bool includeControls, std::function<void(QVariantMap)> ready, QObject *context)
{
  if (!m_connected) {
    if (ready) ready({});
    return;
  }
  QStringList methods = {"GetFanDataCPU", "GetFanDataGPU1", "GetFanDataGPU2",
    "GetCpuFrequencyMHz", "GetCpuPowerValuesJSON", "GetDGpuInfoValuesJSON",
    "GetIGpuInfoValuesJSON", "GetWaterCoolerFanSpeed", "GetWaterCoolerPumpLevel", "GetDisplayBrightness"};
  if (includeControls)
    methods << "GetWebcamSWStatus" << "GetFnLockStatus";
  readUccdBatch(context ? context : this, methods, std::move(ready));
}

namespace {
template <typename Fn>
void connectWatcherOnce(QDBusPendingCallWatcher *watcher, QObject *owner, Fn &&fn)
{
  auto handled = std::make_shared<bool>(false);
  auto invoke = [watcher, handled, fn = std::forward<Fn>(fn)](QDBusPendingCallWatcher *w) mutable {
    if (*handled) return;
    *handled = true;
    fn(w);
  };
  QObject::connect(watcher, &QDBusPendingCallWatcher::finished, owner, invoke);
  if (watcher->isFinished()) {
    QPointer<QDBusPendingCallWatcher> wGuard(watcher);
    QMetaObject::invokeMethod(owner, [wGuard, invoke]() mutable {
      if (wGuard) invoke(wGuard.data());
    }, Qt::QueuedConnection);
  }
}
} // namespace

void UccdClient::setDisplayBrightnessAsync(int brightness, std::function<void(bool)> ready, QObject *context)
{
  if (!mayDispatchUccdMethod("SetDisplayBrightness") || !isConnected()) {
    if (ready) ready(false);
    return;
  }
  QObject *owner = context ? context : this;
  QDBusMessage msg = QDBusMessage::createMethodCall(DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE, QStringLiteral("SetDisplayBrightness"));
  msg.setArguments({ brightness });
  msg.setAutoStartService(false);
  auto *watcher = new QDBusPendingCallWatcher(
    QDBusConnection::systemBus().asyncCall(msg, methodTimeoutMs(QStringLiteral("SetDisplayBrightness"))), owner);
  QPointer<QObject> guard(owner);
  connectWatcherOnce(watcher, owner, [watcher, guard, ready = std::move(ready)](QDBusPendingCallWatcher *finished) {
    const QDBusPendingReply<bool> reply = *finished;
    if (finished == watcher) watcher->deleteLater();
    if (!guard || !ready) return;
    ready(!reply.isError() && reply.value());
  });
}

UccdClient::UccdClient( QObject *parent )
  : QObject( parent )
{
  // Watch for uccd appearing or disappearing on the system bus BEFORE checking
  // isServiceRegistered() in connectToDaemon(), eliminating the startup TOCTOU
  // window where a registration event could be missed.
  m_serviceWatcher = new QDBusServiceWatcher(
    QLatin1String( DBUS_SERVICE ),
    QDBusConnection::systemBus(),
    QDBusServiceWatcher::WatchForOwnerChange,
    this );

  connect( m_serviceWatcher, &QDBusServiceWatcher::serviceRegistered,
           this, &UccdClient::onServiceRegistered );
  connect( m_serviceWatcher, &QDBusServiceWatcher::serviceUnregistered,
           this, &UccdClient::onServiceUnregistered );
  connect( m_serviceWatcher, &QDBusServiceWatcher::serviceOwnerChanged,
           this, &UccdClient::onServiceOwnerChanged );

  // Initial connection attempt (uccd may not be running yet - that's fine)
  connectToDaemon();

  emit connectionStatusChanged( m_connected );
}

// Internal helpers

void UccdClient::subscribeDbusSignals()
{
  // D-Bus match rules keyed by well-known service/path/interface persist across
  // daemon restarts; track per-signal state to avoid duplicate connects on retry.
  auto bus = QDBusConnection::systemBus();
  if ( !m_dbusSignalsSubscribed[0] )
    m_dbusSignalsSubscribed[0] = bus.connect( DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE,
                                              "LightbarSettingsChanged", this,
                                              SIGNAL( lightbarSettingsChanged( QString ) ) );
  if ( !m_dbusSignalsSubscribed[1] )
    m_dbusSignalsSubscribed[1] = bus.connect( DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE,
                                              "PowerDeviceStatusChanged", this,
                                              SIGNAL( powerDeviceStatusChanged( QString ) ) );
  if ( !m_dbusSignalsSubscribed[2] )
    m_dbusSignalsSubscribed[2] = bus.connect( DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE,
                                              "PowerPolicyChanged", this,
                                              SIGNAL( powerPolicyChanged( QString ) ) );
  if ( !m_dbusSignalsSubscribed[3] )
    m_dbusSignalsSubscribed[3] = bus.connect( DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE,
                                              "ProfileChanged", this,
                                              SLOT( onProfileChangedSignal( QString, QString, QString ) ) );
  if ( !m_dbusSignalsSubscribed[4] )
    m_dbusSignalsSubscribed[4] = bus.connect( DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE,
                                              "PowerStateChanged", this,
                                              SLOT( onPowerStateChangedSignal( QString ) ) );
  if ( !m_dbusSignalsSubscribed[5] )
    m_dbusSignalsSubscribed[5] = bus.connect( DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE,
                                              "ModeReapplyPendingChanged", this,
                                              SIGNAL( modeReapplyPendingChanged( bool ) ) );
  if ( !m_dbusSignalsSubscribed[6] )
    m_dbusSignalsSubscribed[6] = bus.connect( DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE,
                                              "WaterCoolerStatusChanged", this,
                                              SIGNAL( waterCoolerStatusChanged( QString ) ) );
}

void UccdClient::connectToDaemon()
{
  // Check if the service actually has an owner on the bus. We must NOT
  // just create a QDBusInterface, because with a D-Bus activation .service
  // file the bus would auto-start uccd during the introspection call that
  // QDBusInterface performs in its constructor.
  if ( auto *busIface = QDBusConnection::systemBus().interface();
       !busIface || !busIface->isServiceRegistered( QLatin1String( DBUS_SERVICE ) ) )
  {
    m_connected = false;
    m_interface.reset();  // no interface while disconnected
    qWarning() << "[UccdClient] uccd D-Bus service not registered on the system bus";
    return;
  }

  // The service is running - safe to introspect without triggering activation.
  // Do NOT pass a parent to QDBusInterface - unique_ptr owns its lifetime.
  QString destination = QLatin1String(DBUS_SERVICE);
  if (readOnlyPreview) {
    destination = QDBusConnection::systemBus().interface()->serviceOwner(destination).value();
    if (destination.isEmpty()) { m_connected = false; m_interface.reset(); return; }
  }
  // A unique owner cannot activate a replacement daemon during a preview read.
  m_interface = std::make_unique< QDBusInterface >(
    destination,
    DBUS_PATH,
    DBUS_INTERFACE,
    QDBusConnection::systemBus() );

  m_connected = m_interface->isValid();

  if ( m_connected )
  {
    subscribeDbusSignals();
  }
  else
  {
    qWarning() << "[UccdClient] uccd D-Bus interface not valid:"
               << m_interface->lastError().message();
    m_interface.reset();
  }
}

// D-Bus service watcher slots

void UccdClient::onServiceRegistered( const QString &service )
{
  Q_UNUSED( service )
  qInfo() << "[UccdClient] uccd appeared on the system bus — reconnecting";
  connectToDaemon();
  emit connectionStatusChanged( m_connected );
}

void UccdClient::onServiceUnregistered( const QString &service )
{
  Q_UNUSED( service )
  qWarning() << "[UccdClient] uccd disappeared from the system bus";
  m_connected = false;
  m_interface.reset();
  emit connectionStatusChanged( false );
}

void UccdClient::onServiceOwnerChanged( const QString &service, const QString &oldOwner, const QString &newOwner )
{
  Q_UNUSED( service )
  if ( !oldOwner.isEmpty() && !newOwner.isEmpty() && oldOwner != newOwner )
  {
    qInfo() << "[UccdClient] uccd bus owner changed" << oldOwner << "->" << newOwner << "— reconnecting";
    connectToDaemon();
    emit connectionStatusChanged( m_connected );
  }
}

bool UccdClient::isConnected() const
{
  return m_connected && m_interface && m_interface->isValid();
}

// Signal handlers
void UccdClient::onProfileChangedSignal( const QString &profileId,
                                         const QString &keyboardProfileId,
                                         const QString &fanProfileId )
{
  emit profileChanged( profileId, keyboardProfileId, fanProfileId );
}

void UccdClient::onPowerStateChangedSignal( const QString &state )
{
  emit powerStateChanged( state );
}

// Template implementations
template< typename T >
std::optional< T > UccdClient::callMethod( const QString &method ) const
{
  if ( !mayDispatchUccdMethod(method) || !isConnected() )
  {
    return std::nullopt;
  }

  const int prevTimeout = m_interface->timeout();
  m_interface->setTimeout( methodTimeoutMs( method ) );
  QDBusReply< T > reply = m_interface->call( method );
  m_interface->setTimeout( prevTimeout );
  if ( reply.isValid() )
  {
    return reply.value();
  }
  else
  {
    qWarning() << "DBus call failed:" << method << "-" << reply.error().message();
    return std::nullopt;
  }
}

template< typename T, typename... Args >
std::optional< T > UccdClient::callMethod( const QString &method, const Args &...args ) const
{
  if ( !mayDispatchUccdMethod(method) || !isConnected() )
  {
    return std::nullopt;
  }

  const int prevTimeout = m_interface->timeout();
  m_interface->setTimeout( methodTimeoutMs( method ) );
  QDBusReply< T > reply = m_interface->call( method, args... );
  m_interface->setTimeout( prevTimeout );
  if ( reply.isValid() )
  {
    return reply.value();
  }
  else
  {
    qWarning() << "DBus call failed:" << method << "-" << reply.error().message();
    return std::nullopt;
  }
}

bool UccdClient::callVoidMethod( const QString &method ) const
{
  if ( !mayDispatchUccdMethod(method) || !isConnected() )
  {
    return false;
  }

  const int prevTimeout = m_interface->timeout();
  m_interface->setTimeout( methodTimeoutMs( method ) );
  QDBusMessage reply = m_interface->call( method );
  m_interface->setTimeout( prevTimeout );
  if ( reply.type() != QDBusMessage::ReplyMessage )
  {
    qWarning() << "DBus call failed:" << method << "-" << reply.errorMessage();
    return false;
  }
  return true;
}

template< typename... Args >
bool UccdClient::callVoidMethod( const QString &method, const Args &...args ) const
{
  if ( !mayDispatchUccdMethod(method) || !isConnected() )
  {
    return false;
  }

  const int prevTimeout = m_interface->timeout();
  m_interface->setTimeout( methodTimeoutMs( method ) );
  QDBusMessage reply = m_interface->call( method, args... );
  m_interface->setTimeout( prevTimeout );
  if ( reply.type() != QDBusMessage::ReplyMessage )
  {
    qWarning() << "DBus call failed:" << method << "-" << reply.errorMessage();
    return false;
  }
  return true;
}

// System Information
std::optional< std::string > UccdClient::getSystemInfoJSON()
{
  if ( auto result = callMethod< QString >( "GetSystemInfoJSON" ) )
  {
    // Preserve OEM identity even when a still-running older daemon reports the
    // compatibility alias as its model. This only changes presentation.
    auto object = QJsonDocument::fromJson(result->toUtf8()).object();
    if (object.value("sysVendor").toString().compare("MECHREVO", Qt::CaseInsensitive) == 0 &&
        !object.value("boardName").toString().isEmpty()) {
      object["manufacturer"] = "MECHREVO";
      object["laptopModel"] = "MECHREVO " + object.value("boardName").toString();
      return QJsonDocument(object).toJson(QJsonDocument::Compact).toStdString();
    }
    return result->toStdString();
  }
  return std::nullopt;
}

std::optional< bool > UccdClient::isDeviceSupported()
{
  return callMethod< bool >( "IsDeviceSupported" );
}

DeviceSupportStatus UccdClient::checkDeviceSupport( QString *errorDetail )
{
  if ( !isConnected() )
    connectToDaemon();

  if ( !isConnected() )
  {
    if ( errorDetail )
      *errorDetail = QStringLiteral( "The uccd service is not registered on the D-Bus system bus." );
    return DeviceSupportStatus::DaemonUnavailable;
  }

  if ( !mayDispatchUccdMethod( QStringLiteral( "IsDeviceSupported" ) ) )
    return DeviceSupportStatus::DaemonUnavailable;

  const int prevTimeout = m_interface->timeout();
  m_interface->setTimeout( methodTimeoutMs( QStringLiteral( "IsDeviceSupported" ) ) );
  QDBusReply< bool > reply = m_interface->call( QStringLiteral( "IsDeviceSupported" ) );
  m_interface->setTimeout( prevTimeout );
  if ( reply.isValid() )
  {
    if ( reply.value() )
      return DeviceSupportStatus::Supported;
    if ( errorDetail )
      *errorDetail = QStringLiteral( "Daemon reported that this hardware model is unsupported." );
    return DeviceSupportStatus::Unsupported;
  }

  const auto err = reply.error();
  if ( errorDetail )
    *errorDetail = err.message();
  if ( err.type() == QDBusError::NoReply || err.type() == QDBusError::TimedOut )
    return DeviceSupportStatus::Timeout;
  return DeviceSupportStatus::DaemonUnavailable;
}

// Profile Management
std::optional< std::string > UccdClient::getDefaultProfilesJSON()
{
  if ( auto result = callMethod< QString >( "GetDefaultProfilesJSON" ) )
  {
    return result->toStdString();
  }
  return std::nullopt;
}

std::optional< std::string > UccdClient::getCpuFrequencyLimitsJSON()
{
  if ( auto result = callMethod< QString >( "GetCpuFrequencyLimitsJSON" ) )
  {
    return result->toStdString();
  }
  return std::nullopt;
}

std::optional< std::string > UccdClient::getDefaultValuesProfileJSON()
{
  if ( auto result = callMethod< QString >( "GetDefaultValuesProfileJSON" ) )
  {
    return result->toStdString();
  }
  return std::nullopt;
}

std::optional< std::string > UccdClient::getCustomProfilesJSON()
{
  if ( auto result = callMethod< QString >( "GetCustomProfilesJSON" ) )
  {
    return result->toStdString();
  }
  return std::nullopt;
}

std::optional< std::string > UccdClient::getActiveProfileJSON()
{
  if ( auto result = callMethod< QString >( "GetActiveProfileJSON" ) )
  {
    return result->toStdString();
  }
  return std::nullopt;
}

std::optional< std::string > UccdClient::getSettingsJSON()
{
  if ( auto result = callMethod< QString >( "GetSettingsJSON" ) )
  {
    return result->toStdString();
  }
  return std::nullopt;
}

std::optional< std::string > UccdClient::getPowerState()
{
  if ( auto result = callMethod< QString >( "GetPowerState" ) )
  {
    return result->toStdString();
  }
  return std::nullopt;
}

std::optional<std::string> UccdClient::getPowerPolicyJSON()
{
  if (auto json = callMethod<QString>("GetPowerPolicyJSON")) return json->toStdString();
  return std::nullopt;
}

std::optional<std::string> UccdClient::getPowerDeviceSettingsJSON()
{
  if(auto json=callMethod<QString>("GetPowerDeviceSettingsJSON")) return json->toStdString();
  return std::nullopt;
}
std::optional<std::string> UccdClient::getPowerDeviceStatusJSON()
{
  if(auto json=callMethod<QString>("GetPowerDeviceStatusJSON")) return json->toStdString();
  return std::nullopt;
}
bool UccdClient::setPowerDeviceSettingsJSON(const std::string &json)
{
  return callMethod<bool>("SetPowerDeviceSettingsJSON",QString::fromStdString(json)).value_or(false);
}
bool UccdClient::scanPowerDevices()
{
  return callMethod<bool>("ScanPowerDevices").value_or(false);
}

std::optional<std::string> UccdClient::getLightbarSettingsJSON()
{
  if(auto json=callMethod<QString>("GetLightbarSettingsJSON")) return json->toStdString();
  return std::nullopt;
}
std::optional<std::string> UccdClient::getLightbarStatusJSON()
{
  if(auto json=callMethod<QString>("GetLightbarStatusJSON")) return json->toStdString();
  return std::nullopt;
}
bool UccdClient::setLightbarSettingsJSON(const std::string &json)
{
  return callMethod<bool>("SetLightbarSettingsJSON",QString::fromStdString(json)).value_or(false);
}
bool UccdClient::triggerLightbarAnimation(bool force)
{
  return callMethod<bool>("TriggerLightbarAnimation",force).value_or(false);
}
std::optional<std::string> UccdClient::getMuxStateJSON()
{
  if(auto json=callMethod<QString>("GetMuxStateJSON")) return json->toStdString();
  return std::nullopt;
}
bool UccdClient::setMuxBootMode(const std::string &mode)
{
  return callMethod<bool>("SetMuxBootMode",QString::fromStdString(mode)).value_or(false);
}

bool UccdClient::setManualPowerMode(const std::string &mode)
{
  return callMethod<bool>("SetManualPowerMode", QString::fromStdString(mode)).value_or(false);
}

bool UccdClient::registerPowerRequest(const std::string &name, const std::string &reason,
                                     const std::string &mode)
{
  return callMethod<bool>("RegisterPowerRequest", QString::fromStdString(name),
                        QString::fromStdString(reason), QString::fromStdString(mode)).value_or(false);
}

bool UccdClient::unregisterPowerRequest(const std::string &name)
{
  return callMethod<bool>("UnregisterPowerRequest", QString::fromStdString(name)).value_or(false);
}

bool UccdClient::setStateMap( const std::string &state, const std::string &profileId )
{
  const QString qState = QString::fromStdString( state );
  const QString qProfileId = QString::fromStdString( profileId );
  return callMethod< bool >( "SetStateMap", qState, qProfileId ).value_or( false );
}

bool UccdClient::setBatchStateMap( const std::map< std::string, std::string > &entries )
{
  QJsonObject obj;
  for ( const auto &[state, profileId] : entries )
    obj[QString::fromStdString( state )] = QString::fromStdString( profileId );
  QString json = QJsonDocument( obj ).toJson( QJsonDocument::Compact );
  return callMethod< bool >( "SetBatchStateMap", json ).value_or( false );
}

bool UccdClient::setActiveProfile( const std::string &profileId )
{
  const QString id = QString::fromStdString( profileId );
  return callMethod< bool >( "SetActiveProfile", id ).value_or( false );
}

static QDBusPendingCallWatcher *dispatchAsyncBoolProfileCall(
  QDBusInterface *iface,
  bool connected,
  const QString &method,
  const QString &payload,
  QObject *context,
  QObject *defaultOwner,
  std::function< void( bool, const QString & ) > callback,
  const QString &rejectMessage )
{
  if ( !connected || !iface )
  {
    if ( callback )
      callback( false, QStringLiteral( "UCC daemon is unavailable" ) );
    return nullptr;
  }

  auto message = QDBusMessage::createMethodCall(
    iface->service(),
    QLatin1String( "/com/uniwill/uccd" ),
    QLatin1String( "com.uniwill.uccd" ),
    method );
  message.setArguments( { payload } );
  message.setAutoStartService( false );
  QDBusPendingCall pending = QDBusConnection::systemBus().asyncCall( message, methodTimeoutMs( method ) );
  QObject *owner = context ? context : defaultOwner;
  auto *watcher = new QDBusPendingCallWatcher( pending, owner );
  QPointer< QObject > guard( owner );
  connectWatcherOnce(
    watcher,
    owner,
    [watcher, guard, cb = std::move( callback ), rejectMessage]( QDBusPendingCallWatcher *finished ) {
      QDBusPendingReply< bool > reply = *finished;
      if ( finished == watcher )
        watcher->deleteLater();
      if ( !guard || !cb )
        return;
      if ( reply.isValid() )
      {
        const bool ok = reply.value();
        cb( ok, ok ? QString() : rejectMessage );
      }
      else
      {
        cb( false, reply.error().message() );
      }
    } );
  return watcher;
}

QDBusPendingCallWatcher *UccdClient::setActiveProfileAsync(
  const std::string &profileId,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  if ( !mayDispatchUccdMethod( QStringLiteral( "SetActiveProfile" ) ) )
  {
    if ( callback )
      callback( false, QStringLiteral( "Blocked in read-only preview mode" ) );
    return nullptr;
  }
  if ( !isConnected() )
  {
    connectToDaemon();
  }
  return dispatchAsyncBoolProfileCall(
    m_interface.get(),
    isConnected(),
    QStringLiteral( "SetActiveProfile" ),
    QString::fromStdString( profileId ),
    context,
    this,
    std::move( callback ),
    QStringLiteral( "Daemon rejected profile switch" ) );
}

bool UccdClient::applyProfile( const std::string &profileJSON )
{
  return callMethod< bool >( "ApplyProfile", QString::fromStdString( profileJSON ) ).value_or( false );
}

QDBusPendingCallWatcher *UccdClient::applyProfileAsync(
  const std::string &profileJSON,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  if ( !mayDispatchUccdMethod( QStringLiteral( "ApplyProfile" ) ) )
  {
    if ( callback )
      callback( false, QStringLiteral( "Blocked in read-only preview mode" ) );
    return nullptr;
  }
  if ( !isConnected() )
  {
    connectToDaemon();
  }
  return dispatchAsyncBoolProfileCall(
    m_interface.get(),
    isConnected(),
    QStringLiteral( "ApplyProfile" ),
    QString::fromStdString( profileJSON ),
    context,
    this,
    std::move( callback ),
    QStringLiteral( "Daemon rejected profile apply" ) );
}

QDBusPendingCallWatcher *UccdClient::callBoolAsync(
  const QString &method,
  const QVariantList &args,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  if ( !mayDispatchUccdMethod( method ) )
  {
    if ( callback )
      callback( false, QStringLiteral( "Blocked in read-only preview mode" ) );
    return nullptr;
  }
  if ( !isConnected() )
  {
    connectToDaemon();
  }
  if ( !isConnected() || !m_interface )
  {
    if ( callback )
      callback( false, QStringLiteral( "UCC daemon is unavailable" ) );
    return nullptr;
  }

  auto message = QDBusMessage::createMethodCall(
    m_interface->service(),
    QLatin1String( DBUS_PATH ),
    QLatin1String( DBUS_INTERFACE ),
    method );
  message.setArguments( args );
  message.setAutoStartService( false );

  QDBusPendingCall pending = QDBusConnection::systemBus().asyncCall( message, methodTimeoutMs( method ) );
  QObject *owner = context ? context : this;
  auto *watcher = new QDBusPendingCallWatcher( pending, owner );
  QPointer< QObject > guard( owner );
  connectWatcherOnce(
    watcher,
    owner,
    [watcher, guard, cb = std::move( callback ), method]( QDBusPendingCallWatcher *finished ) {
      const QDBusMessage reply = finished->reply();
      if ( finished == watcher )
        watcher->deleteLater();
      if ( !guard || !cb )
        return;
      if ( finished->isError() || reply.type() != QDBusMessage::ReplyMessage )
      {
        const QString errMsg = finished->error().isValid() ? finished->error().message() : reply.errorMessage();
        cb( false, errMsg );
        return;
      }
      if ( reply.arguments().isEmpty() )
      {
        cb( true, QString() );
        return;
      }
      const QVariant &front = reply.arguments().front();
      if ( front.metaType().id() != QMetaType::Bool )
      {
        cb( false, QStringLiteral( "Unexpected non-boolean reply for %1" ).arg( method ) );
        return;
      }
      const bool ok = front.toBool();
      cb( ok, ok ? QString() : QStringLiteral( "Daemon rejected %1" ).arg( method ) );
    } );
  return watcher;
}

QDBusPendingCallWatcher *UccdClient::setKeyboardBacklightAsync(
  const std::string &config,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetKeyboardBacklightStatesJSON" ),
    { QString::fromStdString( config ) },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setLightbarSettingsJSONAsync(
  const std::string &json,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetLightbarSettingsJSON" ),
    { QString::fromStdString( json ) },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::triggerLightbarAnimationAsync(
  bool force,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "TriggerLightbarAnimation" ),
    { force },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setPowerDeviceSettingsJSONAsync(
  const std::string &json,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetPowerDeviceSettingsJSON" ),
    { QString::fromStdString( json ) },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::scanPowerDevicesAsync(
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "ScanPowerDevices" ),
    {},
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::saveCustomProfileAsync(
  const std::string &profileJSON,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SaveCustomProfile" ),
    { QString::fromStdString( profileJSON ) },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::deleteCustomProfileAsync(
  const std::string &profileId,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "DeleteCustomProfile" ),
    { QString::fromStdString( profileId ) },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setBatchStateMapAsync(
  const std::map< std::string, std::string > &entries,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  QJsonObject obj;
  for ( const auto &[state, profileId] : entries )
    obj[QString::fromStdString( state )] = QString::fromStdString( profileId );
  const QString json = QJsonDocument( obj ).toJson( QJsonDocument::Compact );
  return callBoolAsync(
    QStringLiteral( "SetBatchStateMap" ),
    { json },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setMuxBootModeAsync(
  const std::string &mode,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetMuxBootMode" ),
    { QString::fromStdString( mode ) },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setManualPowerModeAsync(
  const std::string &mode,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetManualPowerMode" ),
    { QString::fromStdString( mode ) },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::getModeButtonActionAsync(
  QObject *context,
  std::function< void( const std::optional< std::string > &, const QString & ) > callback )
{
  const QString method = QStringLiteral( "GetModeButtonAction" );
  if ( !mayDispatchUccdMethod( method ) )
  {
    if ( callback )
      callback( std::nullopt, QStringLiteral( "Blocked in read-only preview mode" ) );
    return nullptr;
  }
  if ( !isConnected() )
  {
    connectToDaemon();
  }
  if ( !isConnected() || !m_interface )
  {
    if ( callback )
      callback( std::nullopt, QStringLiteral( "UCC daemon is unavailable" ) );
    return nullptr;
  }

  auto message = QDBusMessage::createMethodCall(
    m_interface->service(),
    QLatin1String( DBUS_PATH ),
    QLatin1String( DBUS_INTERFACE ),
    method );
  message.setAutoStartService( false );

  QDBusPendingCall pending = QDBusConnection::systemBus().asyncCall( message, methodTimeoutMs( method ) );
  QObject *owner = context ? context : this;
  auto *watcher = new QDBusPendingCallWatcher( pending, owner );
  QPointer< QObject > guard( context );
  const bool hasContext = ( context != nullptr );
  connectWatcherOnce(
    watcher,
    owner,
    [watcher, guard, hasContext, cb = std::move( callback )]( QDBusPendingCallWatcher *finished ) {
      const QDBusMessage reply = finished->reply();
      if ( finished == watcher )
        watcher->deleteLater();
      if ( hasContext && !guard )
        return;
      if ( !cb )
        return;
      if ( reply.type() == QDBusMessage::ErrorMessage )
      {
        cb( std::nullopt, reply.errorMessage() );
        return;
      }
      if ( reply.arguments().isEmpty() )
      {
        cb( std::nullopt, QStringLiteral( "Empty reply for GetModeButtonAction" ) );
        return;
      }
      cb( reply.arguments().front().toString().toStdString(), QString() );
    } );
  return watcher;
}

QDBusPendingCallWatcher *UccdClient::setModeButtonActionAsync(
  const std::string &action,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetModeButtonAction" ),
    { QString::fromStdString( action ) },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::getHotkeyActionsJsonAsync(
  QObject *context,
  std::function< void( const std::optional< std::string > &, const QString & ) > callback )
{
  const QString method = QStringLiteral( "GetHotkeyActionsJSON" );
  if ( !mayDispatchUccdMethod( method ) )
  {
    if ( callback )
      callback( std::nullopt, QStringLiteral( "Blocked in read-only preview mode" ) );
    return nullptr;
  }
  if ( !isConnected() )
  {
    connectToDaemon();
  }
  if ( !isConnected() || !m_interface )
  {
    if ( callback )
      callback( std::nullopt, QStringLiteral( "UCC daemon is unavailable" ) );
    return nullptr;
  }

  auto message = QDBusMessage::createMethodCall(
    m_interface->service(),
    QLatin1String( DBUS_PATH ),
    QLatin1String( DBUS_INTERFACE ),
    method );
  message.setAutoStartService( false );

  QDBusPendingCall pending = QDBusConnection::systemBus().asyncCall( message, methodTimeoutMs( method ) );
  QObject *owner = context ? context : this;
  auto *watcher = new QDBusPendingCallWatcher( pending, owner );
  QPointer< QObject > guard( context );
  const bool hasContext = ( context != nullptr );
  connectWatcherOnce(
    watcher,
    owner,
    [watcher, guard, hasContext, cb = std::move( callback )]( QDBusPendingCallWatcher *finished ) {
      const QDBusMessage reply = finished->reply();
      if ( finished == watcher )
        watcher->deleteLater();
      if ( hasContext && !guard )
        return;
      if ( !cb )
        return;
      if ( reply.type() == QDBusMessage::ErrorMessage )
      {
        cb( std::nullopt, reply.errorMessage() );
        return;
      }
      if ( reply.arguments().isEmpty() )
      {
        cb( std::nullopt, QStringLiteral( "Empty reply for GetHotkeyActionsJSON" ) );
        return;
      }
      cb( reply.arguments().front().toString().toStdString(), QString() );
    } );
  return watcher;
}

QDBusPendingCallWatcher *UccdClient::setHotkeyActionAsync(
  const std::string &key,
  const std::string &action,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetHotkeyAction" ),
    { QString::fromStdString( key ), QString::fromStdString( action ) },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setWebcamEnabledAsync(
  bool enabled,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetWebcam" ),
    { enabled },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setFnLockAsync(
  bool enabled,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetFnLockStatus" ),
    { enabled },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setChargingProfileAsync(
  const std::string &profileDescriptor,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetChargingProfile" ),
    { QString::fromStdString( profileDescriptor ) },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setChargingPriorityAsync(
  const std::string &priorityDescriptor,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetChargingPriority" ),
    { QString::fromStdString( priorityDescriptor ) },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setChargeStartThresholdAsync(
  int value,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetChargeStartThreshold" ),
    { value },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setChargeEndThresholdAsync(
  int value,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetChargeEndThreshold" ),
    { value },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setChargeTypeAsync(
  const std::string &type,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetChargeType" ),
    { QString::fromStdString( type ) },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setWaterCoolerAutoControlAsync(
  bool enabled,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetWaterCoolerAutoControl" ),
    { enabled },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setWaterCoolerFanSpeedAsync(
  int dutyCyclePercent,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetWaterCoolerFanSpeed" ),
    { dutyCyclePercent },
    context,
    std::move( callback ) );
}

QDBusPendingCallWatcher *UccdClient::setWaterCoolerPumpVoltageAsync(
  int voltageCode,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetWaterCoolerPumpVoltage" ),
    { voltageCode },
    context,
    std::move( callback ) );
}

bool UccdClient::saveCustomProfile( [[maybe_unused]] [[maybe_unused]] const std::string &profileJSON )
{
  return callMethod< bool >( "SaveCustomProfile", QString::fromStdString( profileJSON ) ).value_or( false );
}

bool UccdClient::deleteCustomProfile( [[maybe_unused]] const std::string &profileId )
{
  return callMethod< bool >( "DeleteCustomProfile", QString::fromStdString( profileId ) ).value_or( false );
}

std::optional< std::string > UccdClient::getFanProfile( const std::string &fanProfileId )
{
  if ( auto result = callMethod< QString >( "GetFanProfile", QString::fromStdString( fanProfileId ) ) )
  {
    return result->toStdString();
  }
  return std::nullopt;
}

std::optional< std::string > UccdClient::getFanProfilesJSON()
{
  if ( auto result = callMethod< QString >( "GetFanProfileNames" ) )
  {
    return result->toStdString();
  }
  return std::nullopt;
}

std::optional< bool > UccdClient::setFanProfile( const std::string &fanProfileId, const std::string &json )
{ return callMethod< bool >( "SetFanProfile", QString::fromStdString( fanProfileId ), QString::fromStdString( json ) ); }

bool UccdClient::setDisplayBrightness( int brightness )
{ return callMethod<bool>("SetDisplayBrightness", brightness).value_or(false); }

std::optional< int > UccdClient::getDisplayBrightness()
{
  return callMethod< int >( "GetDisplayBrightness" );
}

bool UccdClient::setWebcamEnabled( bool enabled )
{
  return callMethod< bool >( "SetWebcam", enabled ).value_or( false );
}

std::optional< bool > UccdClient::getWebcamEnabled()
{
  return callMethod< bool >( "GetWebcamSWStatus" );
}

// Device Capability Queries
std::optional< bool > UccdClient::getWaterCoolerSupported()
{
  return callMethod< bool >( "GetWaterCoolerSupported" );
}

std::optional< bool > UccdClient::getCTGPAdjustmentSupported()
{
  return callMethod< bool >( "GetCTGPAdjustmentSupported" );
}

std::optional< bool > UccdClient::getKeyboardBacklightControlSupported()
{
  return callMethod< bool >( "GetKeyboardBacklightControlSupported" );
}

std::optional< bool > UccdClient::getHwpDynamicBoostSupported()
{
  return callMethod< bool >( "GetHwpDynamicBoostSupported" );
}

// Fn Lock
bool UccdClient::setFnLock( bool enabled )
{
  return callVoidMethod( "SetFnLockStatus", enabled );
}

std::optional< bool > UccdClient::getFnLock()
{
  return callMethod< bool >( "GetFnLockStatus" );
}

bool UccdClient::setDisplayRefreshRate( const std::string &display, int refreshRate )
{
  const QString qDisplay = QString::fromStdString( display );
  return callMethod< bool >( "SetDisplayRefreshRate", qDisplay, refreshRate ).value_or( false );
}

std::optional< std::vector< std::string > > UccdClient::getAvailableCpuGovernors()
{
  auto jsonStr = callMethod< QString >( "GetAvailableGovernors" );
  if ( !jsonStr )
    return std::nullopt;

  QJsonDocument doc = QJsonDocument::fromJson( jsonStr->toUtf8() );
  if ( !doc.isArray() )
    return std::nullopt;

  QJsonArray array = doc.array();
  std::vector< std::string > governors;
  for ( const QJsonValue &value : array )
  {
    if ( value.isString() )
    {
      governors.push_back( value.toString().toStdString() );
    }
  }
  return governors;
}

std::optional< std::vector< std::string > > UccdClient::getAvailableEPPs()
{
  auto jsonStr = callMethod< QString >( "GetAvailableEPPs" );
  if ( !jsonStr )
    return std::nullopt;

  QJsonDocument doc = QJsonDocument::fromJson( jsonStr->toUtf8() );
  if ( !doc.isArray() )
    return std::nullopt;

  QJsonArray array = doc.array();
  std::vector< std::string > epps;
  for ( const QJsonValue &value : array )
  {
    if ( value.isString() )
    {
      epps.push_back( value.toString().toStdString() );
    }
  }
  return epps;
}

std::optional< int > UccdClient::getCpuCoreCount()
{
  return callMethod< int >( "GetCpuCoreCount" );
}

bool UccdClient::setFanProfileCPU( const std::string &pointsJSON )
{
  const QString js = QString::fromStdString( pointsJSON );
  return callMethod< bool, QString >( "SetFanProfileCPU", js ).value_or( false );
}

bool UccdClient::setFanProfileDGPU( const std::string &pointsJSON )
{
  const QString js = QString::fromStdString( pointsJSON );
  return callMethod< bool, QString >( "SetFanProfileDGPU", js ).value_or( false );
}

bool UccdClient::enableWaterCooler( bool enable )
{
  return callMethod< bool, bool >( "EnableWaterCooler", enable ).value_or( false );
}

std::optional< bool > UccdClient::isWaterCoolerEnabled()
{
  return callMethod< bool >( "IsWaterCoolerEnabled" );
}

bool UccdClient::applyFanProfiles( const std::string &fanProfilesJSON )
{
  const QString js = QString::fromStdString( fanProfilesJSON );
  return callMethod< bool, QString >( "ApplyFanProfiles", js ).value_or( false );
}

bool UccdClient::revertFanProfiles()
{
  return callMethod< bool >( "RevertFanProfiles" ).value_or( false );
}

std::optional< std::vector< int > > UccdClient::getODMPowerLimits()
{
  auto jsonStr = callMethod< QString >( "ODMPowerLimitsJSON" );
  if ( !jsonStr )
    return std::nullopt;

  QJsonDocument doc = QJsonDocument::fromJson( jsonStr->toUtf8() );
  if ( !doc.isArray() )
    return std::nullopt;

  QJsonArray array = doc.array();
  std::vector< int > limits;
  for ( const QJsonValue &value : array )
  {
    if ( value.isObject() )
    {
      QJsonObject obj = value.toObject();
      if ( obj.contains( "max" ) && obj["max"].isDouble() )
      {
        limits.push_back( obj["max"].toInt() );
      }
    }
  }
  return limits;
}

bool UccdClient::setChargingProfile( const std::string &profileDescriptor )
{
  return callMethod< bool >( "SetChargingProfile", QString::fromStdString( profileDescriptor ) ).value_or( false );
}

std::optional< std::string > UccdClient::getChargingProfilesAvailable()
{
  if ( auto result = callMethod< QString >( "GetChargingProfilesAvailable" ) )
    return result->toStdString();

  return std::nullopt;
}

std::optional< std::string > UccdClient::getCurrentChargingProfile()
{
  if ( auto result = callMethod< QString >( "GetCurrentChargingProfile" ) )
    return result->toStdString();

  return std::nullopt;
}

std::optional< std::string > UccdClient::getChargingPrioritiesAvailable()
{
  if ( auto result = callMethod< QString >( "GetChargingPrioritiesAvailable" ) )
    return result->toStdString();

  return std::nullopt;
}

std::optional< std::string > UccdClient::getCurrentChargingPriority()
{
  if ( auto result = callMethod< QString >( "GetCurrentChargingPriority" ) )
    return result->toStdString();

  return std::nullopt;
}

bool UccdClient::setChargingPriority( const std::string &priorityDescriptor )
{
  return callMethod< bool >( "SetChargingPriority", QString::fromStdString( priorityDescriptor ) ).value_or( false );
}

std::optional< std::string > UccdClient::getChargeStartAvailableThresholds()
{
  if ( auto result = callMethod< QString >( "GetChargeStartAvailableThresholds" ) )
    return result->toStdString();

  return std::nullopt;
}

std::optional< std::string > UccdClient::getChargeEndAvailableThresholds()
{
  if ( auto result = callMethod< QString >( "GetChargeEndAvailableThresholds" ) )
    return result->toStdString();

  return std::nullopt;
}

std::optional< int > UccdClient::getChargeStartThreshold()
{
  return callMethod< int >( "GetChargeStartThreshold" );
}

std::optional< int > UccdClient::getChargeEndThreshold()
{
  return callMethod< int >( "GetChargeEndThreshold" );
}

bool UccdClient::setChargeStartThreshold( int value )
{
  return callMethod< bool >( "SetChargeStartThreshold", value ).value_or( false );
}

bool UccdClient::setChargeEndThreshold( int value )
{
  return callMethod< bool >( "SetChargeEndThreshold", value ).value_or( false );
}

std::optional< std::string > UccdClient::getChargeType()
{
  if ( auto result = callMethod< QString >( "GetChargeType" ) )
    return result->toStdString();

  return std::nullopt;
}

bool UccdClient::setChargeType( const std::string &type )
{
  return callMethod< bool >( "SetChargeType", QString::fromStdString( type ) ).value_or( false );
}

bool UccdClient::setNVIDIAPowerOffset( int offset )
{
  return callMethod< bool >( "SetNVIDIAPowerOffset", offset ).value_or( false );
}

std::optional< int > UccdClient::getNVIDIAPowerOffset()
{
  // Read the cTGP offset from the currently active profile
  if ( auto json = getActiveProfileJSON() )
  {
    if ( QJsonDocument doc = QJsonDocument::fromJson( QString::fromStdString( *json ).toUtf8() ); doc.isObject() )
    {
      QJsonObject obj = doc.object();
      if ( obj.contains( "nvidiaCTGPOffset" ) )
        return obj["nvidiaCTGPOffset"].toInt();
    }
  }
  return std::nullopt;
}

std::optional< int > UccdClient::getNVIDIAPowerCTRLMaxPowerLimit()
{
  return callMethod< int >( "GetNVIDIAPowerCTRLMaxPowerLimit" );
}

std::optional< int > UccdClient::getNVIDIAPowerCTRLDefaultPowerLimit()
{
  return callMethod< int >( "GetNVIDIAPowerCTRLDefaultPowerLimit" );
}

std::optional< bool > UccdClient::getNVIDIAPowerCTRLAvailable()
{
  return callMethod< bool >( "GetNVIDIAPowerCTRLAvailable" );
}

std::optional< std::string > UccdClient::getPrimeProfile()
{
  if ( auto result = callMethod< QString >( "GetPrimeState" ) )
    return result->toStdString();
  return std::nullopt;
}

bool UccdClient::setKeyboardBacklight( const std::string &config )
{
  return callMethod< bool, QString >( "SetKeyboardBacklightStatesJSON", QString::fromStdString( config ) ).value_or( false );
}

std::optional< std::string > UccdClient::getKeyboardBacklightInfo()
{
  if ( auto caps = callMethod< QString >( "GetKeyboardBacklightCapabilitiesJSON" ); caps )
  {
    return caps->toStdString();
  }
  return std::nullopt;
}

std::optional< std::string > UccdClient::getKeyboardBacklightStates()
{
  if ( auto states = callMethod< QString >( "GetKeyboardBacklightStatesJSON" ); states )
  {
    return states->toStdString();
  }
  return std::nullopt;
}

std::optional< std::string > UccdClient::getCustomKeyboardProfiles()
{
  if ( auto json = callMethod< QString >( "GetCustomKeyboardProfilesJSON" ); json )
  {
    return json->toStdString();
  }
  return std::nullopt;
}

bool UccdClient::saveCustomKeyboardProfile( const std::string &id, const std::string &name, const std::string &json )
{
  return callMethod< bool, QString, QString, QString >( "SaveCustomKeyboardProfile", 
         QString::fromStdString( id ), 
         QString::fromStdString( name ), 
         QString::fromStdString( json ) ).value_or( false );
}

bool UccdClient::deleteCustomKeyboardProfile( const std::string &id )
{
  return callMethod< bool, QString >( "DeleteCustomKeyboardProfile", QString::fromStdString( id ) ).value_or( false );
}

std::optional< std::string > UccdClient::getCustomFanProfiles()
{
  if ( auto json = callMethod< QString >( "GetCustomFanProfilesJSON" ) )
    return json->toStdString();
  return std::nullopt;
}

bool UccdClient::saveCustomFanProfile( const std::string &id, const std::string &name, const std::string &json )
{
  return callMethod< bool, QString, QString, QString >( "SaveCustomFanProfile",
         QString::fromStdString( id ),
         QString::fromStdString( name ),
         QString::fromStdString( json ) ).value_or( false );
}

bool UccdClient::deleteCustomFanProfile( const std::string &id )
{
  return callMethod< bool, QString >( "DeleteCustomFanProfile", QString::fromStdString( id ) ).value_or( false );
}

namespace
{
std::optional< int > readFanDataValue( QDBusInterface *iface, const QString &method, const QString &key )
{
  if ( !iface )
  {
    return std::nullopt;
  }

  const int prevTimeout = iface->timeout();
  iface->setTimeout( methodTimeoutMs( method ) );
  QDBusMessage reply = iface->call( method );
  iface->setTimeout( prevTimeout );
  if ( reply.type() == QDBusMessage::ErrorMessage || reply.arguments().isEmpty() )
  {
    return std::nullopt;
  }

  // The adaptor returns QVariantMap (D-Bus a{sv}).
  // Each value in the outer map is a variant wrapping another a{sv}.
  // Demarshall the outer map first.
  QVariantMap outerMap = qdbus_cast< QVariantMap >( reply.arguments().at( 0 ).value< QDBusArgument >() );
  if ( !outerMap.contains( key ) )
    return std::nullopt;

  // The inner value is a variant containing a QDBusArgument for the nested a{sv}.
  QVariant innerVariant = outerMap.value( key );
  QVariantMap innerMap;
  if ( innerVariant.canConvert< QDBusArgument >() )
    innerMap = qdbus_cast< QVariantMap >( innerVariant.value< QDBusArgument >() );
  else
    innerMap = innerVariant.toMap();

  if ( !innerMap.contains( "data" ) )
    return std::nullopt;

  int value = innerMap.value( "data" ).toInt();

  // Treat entries with a zero timestamp as missing data
  if ( innerMap.contains( "timestamp" ) )
  {
    qint64 ts = innerMap.value( "timestamp" ).toLongLong();
    if ( ts == 0 )
    {
      // Silently treat as missing data - this is normal during startup
      // before fan monitoring worker has collected initial readings
      return std::nullopt;
    }
  }

  if ( value >= 0 )
    return value;

  return std::nullopt;
}

std::optional< int > readJsonInt( QDBusInterface *iface, const QString &method, const QString &key, bool allowNegative = false )
{
  if ( !iface )
  {
    return std::nullopt;
  }

  const int prevTimeout = iface->timeout();
  iface->setTimeout( 1500 );
  QDBusMessage reply = iface->call( method );
  iface->setTimeout( prevTimeout );
  if ( reply.type() == QDBusMessage::ErrorMessage || reply.arguments().isEmpty() )
  {
    return std::nullopt;
  }

  const QString json = reply.arguments().at( 0 ).toString();
  QJsonDocument doc = QJsonDocument::fromJson( json.toUtf8() );
  if ( doc.isNull() || !doc.isObject() )
  {
    return std::nullopt;
  }

  QJsonObject obj = doc.object();
  if ( !obj.contains( key ) || !obj[ key ].isDouble() )
  {
    return std::nullopt;
  }

  int val = obj[ key ].toInt();
  return ( allowNegative || val >= 0 ) ? std::optional< int >( val ) : std::nullopt;
}

std::optional< double > readJsonDouble( QDBusInterface *iface, const QString &method, const QString &key )
{
  if ( !iface )
  {
    return std::nullopt;
  }

  const int prevTimeout = iface->timeout();
  iface->setTimeout( methodTimeoutMs( method ) );
  QDBusMessage reply = iface->call( method );
  iface->setTimeout( prevTimeout );
  if ( reply.type() == QDBusMessage::ErrorMessage || reply.arguments().isEmpty() )
  {
    return std::nullopt;
  }

  const QString json = reply.arguments().at( 0 ).toString();
  QJsonDocument doc = QJsonDocument::fromJson( json.toUtf8() );
  if ( doc.isNull() || !doc.isObject() )
  {
    return std::nullopt;
  }

  QJsonObject obj = doc.object();
  if ( !obj.contains( key ) )
  {
    return std::nullopt;
  }

  double val = obj[ key ].toDouble();
  return ( val >= 0.0 ) ? std::optional< double >( val ) : std::nullopt;
}

std::optional< std::string > readJsonString( QDBusInterface *iface, const QString &method, const QString &key )
{
  if ( !iface )
  {
    return std::nullopt;
  }

  const int prevTimeout = iface->timeout();
  iface->setTimeout( methodTimeoutMs( method ) );
  QDBusMessage reply = iface->call( method );
  iface->setTimeout( prevTimeout );
  if ( reply.type() == QDBusMessage::ErrorMessage || reply.arguments().isEmpty() )
  {
    return std::nullopt;
  }

  const QString json = reply.arguments().at( 0 ).toString();
  QJsonDocument doc = QJsonDocument::fromJson( json.toUtf8() );
  if ( doc.isNull() || !doc.isObject() )
  {
    return std::nullopt;
  }

  QJsonObject obj = doc.object();
  if ( !obj.contains( key ) || !obj[ key ].isString() )
  {
    return std::nullopt;
  }

  return obj[ key ].toString().toStdString();
}
} // namespace

// System Monitoring implementations
std::optional< int > UccdClient::getCpuTemperature()
{
  return readFanDataValue( m_interface.get(), "GetFanDataCPU", "temp" );
}

std::optional< int > UccdClient::getGpuTemperature()
{
  if ( auto temp = readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "temp" ) )
    return temp;

  return readJsonInt( m_interface.get(), "GetIGpuInfoValuesJSON", "temp" );
}

std::optional< int > UccdClient::getIGpuTemperature()
{
  return readJsonInt( m_interface.get(), "GetIGpuInfoValuesJSON", "temp" );
}

std::optional< int > UccdClient::getCpuFrequency()
{
  // Read from daemon (sysfs reading moved to HardwareMonitorWorker)
  return callMethod< int >( "GetCpuFrequencyMHz" );
}

std::optional< int > UccdClient::getGpuFrequency()
{
  if ( auto freq = readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "coreFrequency" ) )
  {
    return freq;
  }
  return readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "coreFreq" );
}

std::optional< int > UccdClient::getIGpuFrequency()
{
  return readJsonInt( m_interface.get(), "GetIGpuInfoValuesJSON", "coreFrequency" );
}

std::optional< double > UccdClient::getCpuPower()
{
  return readJsonDouble( m_interface.get(), "GetCpuPowerValuesJSON", "powerDraw" );
}

std::optional< double > UccdClient::getGpuPower()
{
  if ( auto power = readJsonDouble( m_interface.get(), "GetDGpuInfoValuesJSON", "powerDraw" ) )
  {
    return power;
  }
  return readJsonDouble( m_interface.get(), "GetIGpuInfoValuesJSON", "powerDraw" );
}

std::optional< double > UccdClient::getIGpuPower()
{
  return readJsonDouble( m_interface.get(), "GetIGpuInfoValuesJSON", "powerDraw" );
}

// Extended discrete GPU metrics

std::optional< int > UccdClient::getDGpuComputeUtilPct()
{
  auto v = readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "computeUtilPct" );
  return ( v && *v >= 0 ) ? v : std::nullopt;
}

std::optional< int > UccdClient::getDGpuMemoryUtilPct()
{
  auto v = readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "memoryUtilPct" );
  return ( v && *v >= 0 ) ? v : std::nullopt;
}

std::optional< int > UccdClient::getDGpuVramUsedMiB()
{
  auto v = readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "vramUsedMiB" );
  return ( v && *v >= 0 ) ? v : std::nullopt;
}

std::optional< int > UccdClient::getDGpuVramTotalMiB()
{
  auto v = readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "vramTotalMiB" );
  return ( v && *v >= 0 ) ? v : std::nullopt;
}

std::optional< std::string > UccdClient::getDGpuPerfLimitReason()
{
  auto v = readJsonString( m_interface.get(), "GetDGpuInfoValuesJSON", "perfLimitReason" );
  return ( v && !v->empty() ) ? v : std::nullopt;
}

std::optional< int > UccdClient::getDGpuEncoderUtilPct()
{
  auto v = readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "encoderUtilPct" );
  return ( v && *v >= 0 ) ? v : std::nullopt;
}

std::optional< int > UccdClient::getDGpuDecoderUtilPct()
{
  auto v = readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "decoderUtilPct" );
  return ( v && *v >= 0 ) ? v : std::nullopt;
}

std::optional< int > UccdClient::getDGpuCurrentPstate()
{
  auto v = readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "currentPstate" );
  return ( v && *v >= 0 ) ? v : std::nullopt;
}

std::optional< int > UccdClient::getDGpuGrClockOffsetMHz()
{
  auto v = readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "grClockOffsetMHz", true );
  return ( v && *v != -999 ) ? v : std::nullopt;
}

std::optional< int > UccdClient::getDGpuMemClockOffsetMHz()
{
  auto v = readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "memClockOffsetMHz", true );
  return ( v && *v != -999 ) ? v : std::nullopt;
}

std::optional< int > UccdClient::getDGpuVramFrequencyMHz()
{
  auto v = readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "vramFrequency" );
  return ( v && *v >= 0 ) ? v : std::nullopt;
}

std::optional< int > UccdClient::getDGpuCoreVoltageMv()
{
  auto v = readJsonInt( m_interface.get(), "GetDGpuInfoValuesJSON", "coreVoltageMv" );
  return ( v && *v >= 0 ) ? v : std::nullopt;
}

std::optional< int > UccdClient::getFanSpeedRPM()
{
  if ( auto rpm = readFanDataValue( m_interface.get(), "GetFanDataCPU", "realRpm" );
       rpm && *rpm >= 0 )
  {
    return rpm;
  }
  return std::nullopt;
}

std::optional< int > UccdClient::getGpuFanSpeedRPM()
{
  auto gpu1 = readFanDataValue( m_interface.get(), "GetFanDataGPU1", "realRpm" );
  auto gpu2 = readFanDataValue( m_interface.get(), "GetFanDataGPU2", "realRpm" );
  if ( gpu1 && *gpu1 < 0 ) gpu1.reset();
  if ( gpu2 && *gpu2 < 0 ) gpu2.reset();

  if ( gpu1 && gpu2 )
  {
    return static_cast< int >( ( *gpu1 + *gpu2 ) / 2 );
  }
  if ( gpu1 )
  {
    return gpu1;
  }
  if ( gpu2 )
  {
    return gpu2;
  }
  return std::nullopt;
}

// Return raw fan speed percentage (0-100) as reported by uccd
std::optional< int > UccdClient::getFanSpeedPercent()
{
  return readFanDataValue( m_interface.get(), "GetFanDataCPU", "speed" );
}

std::optional< int > UccdClient::getGpuFanSpeedPercent()
{
  auto gpu1 = readFanDataValue( m_interface.get(), "GetFanDataGPU1", "speed" );
  auto gpu2 = readFanDataValue( m_interface.get(), "GetFanDataGPU2", "speed" );

  if ( gpu1 && gpu2 )
  {
    return static_cast< int >( ( *gpu1 + *gpu2 ) / 2 );
  }
  if ( gpu1 )
  {
    return *gpu1;
  }
  if ( gpu2 )
  {
    return *gpu2;
  }
  return std::nullopt;
}

// Water cooler control
bool UccdClient::setWaterCoolerAutoControl( bool enabled )
{
  return callMethod< bool, bool >( "SetWaterCoolerAutoControl", enabled ).value_or( false );
}

bool UccdClient::setWaterCoolerFanSpeed( int dutyCyclePercent )
{
  return callMethod< bool, int >( "SetWaterCoolerFanSpeed", dutyCyclePercent ).value_or( false );
}

bool UccdClient::setWaterCoolerPumpVoltage( int voltageCode )
{
  return callMethod< bool, int >( "SetWaterCoolerPumpVoltage", voltageCode ).value_or( false );
}

bool UccdClient::setWaterCoolerLEDColor( int r, int g, int b, int mode )
{
  return callMethod< bool, int, int, int, int >( "SetWaterCoolerLEDColor", r, g, b, mode ).value_or( false );
}

bool UccdClient::turnOffWaterCoolerLED()
{
  return callMethod< bool >( "TurnOffWaterCoolerLED" ).value_or( false );
}

// Water cooler readings
std::optional< int > UccdClient::getWaterCoolerFanSpeed()
{
  return callMethod< int >( "GetWaterCoolerFanSpeed" );
}

std::optional< int > UccdClient::getWaterCoolerPumpLevel()
{
  return callMethod< int >( "GetWaterCoolerPumpLevel" );
}

// Monitoring history

std::optional< QByteArray > UccdClient::getMonitorDataSince( qint64 sinceTimestampMs )
{
  return callMethod< QByteArray >( "GetMonitorDataSince", static_cast< qlonglong >( sinceTimestampMs ) );
}

bool UccdClient::setMonitorHistoryHorizon( int seconds )
{
  return callVoidMethod( "SetMonitorHistoryHorizon", seconds );
}

std::optional< int > UccdClient::getMonitorHistoryHorizon()
{
  return callMethod< int >( "GetMonitorHistoryHorizon" );
}

} // namespace ucc
