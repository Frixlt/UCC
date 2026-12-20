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

#include "UccdClient.hpp"
#include "AsyncRead.hpp"
#include "DbusConstants.hpp"
#include "PreviewMode.hpp"

#include <QDBusArgument>
#include <QDBusConnectionInterface>
#include <QDBusError>
#include <QDBusMessage>
#include <QDBusPendingCall>
#include <QDBusPendingCallWatcher>
#include <QDBusReply>
#include <QDebug>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QPointer>
#include <QVariantMap>
#include <QtGlobal>
#include <cmath>
#include <cstdlib>
#include <limits>
#include <numeric>

#include <algorithm>
#include <array>

namespace ucc
{

static std::optional< bool > parseEnvBool( const QString &raw )
{
  const QString v = raw.trimmed().toLower();
  if ( v == QLatin1String( "1" ) || v == QLatin1String( "true" ) ||
       v == QLatin1String( "yes" ) || v == QLatin1String( "on" ) )
    return true;
  if ( v == QLatin1String( "0" ) || v == QLatin1String( "false" ) ||
       v == QLatin1String( "no" ) || v == QLatin1String( "off" ) )
    return false;
  return std::nullopt;
}

ResolvedDbusTarget resolveDbusTarget()
{
  const char *rawService = std::getenv( "UCCD_DBUS_SERVICE" );
  const char *rawSession = std::getenv( "UCCD_DBUS_SESSION" );
  if ( ( !rawService || !*rawService ) && ( !rawSession || !*rawSession ) )
    return ResolvedDbusTarget{ dbusService(), false };

  const QString customService =
    rawService ? QString::fromLocal8Bit( rawService ).trimmed() : QString();
  const std::optional< bool > sessionOverride =
    rawSession ? parseEnvBool( QString::fromLocal8Bit( rawSession ) ) : std::nullopt;
  const bool useSession = sessionOverride.value_or( !customService.isEmpty() );
  const QString serviceName = customService.isEmpty() ? dbusService() : customService;
  return ResolvedDbusTarget{ serviceName, useSession };
}

int methodTimeoutMs( const QString &method )
{
  // Polkit-gated Control and ManageHardware setters can wait up to 30 s for an
  // interactive authentication dialog; give them a 45 s D-Bus timeout so they
  // do not time out prematurely. Kept sorted for O(log N) binary_search.
  static constexpr std::array< QLatin1String, 54 > kPolkitMethods = {
    QLatin1String( "AddCustomProfile" ),
    QLatin1String( "ApplyFanProfiles" ),
    QLatin1String( "ApplyProfile" ),
    QLatin1String( "ConsumeModeReapplyPending" ),
    QLatin1String( "DeleteCustomFanProfile" ),
    QLatin1String( "DeleteCustomKeyboardProfile" ),
    QLatin1String( "DeleteCustomProfile" ),
    QLatin1String( "EnableWaterCooler" ),
    QLatin1String( "ExecuteActionJSON" ),
    QLatin1String( "RegisterPowerRequest" ),
    QLatin1String( "RevertFanProfiles" ),
    QLatin1String( "SaveCustomFanProfile" ),
    QLatin1String( "SaveCustomKeyboardProfile" ),
    QLatin1String( "SaveCustomProfile" ),
    QLatin1String( "ScanPowerDevices" ),
    QLatin1String( "SetActiveProfile" ),
    QLatin1String( "SetBatchStateMap" ),
    QLatin1String( "SetChargeEndThreshold" ),
    QLatin1String( "SetChargeStartThreshold" ),
    QLatin1String( "SetChargeType" ),
    QLatin1String( "SetChargingPriority" ),
    QLatin1String( "SetChargingProfile" ),
    QLatin1String( "SetDGpuD0Metrics" ),
    QLatin1String( "SetDisplayBrightness" ),
    QLatin1String( "SetDisplayRefreshRate" ),
    QLatin1String( "SetFanProfile" ),
    QLatin1String( "SetFanProfileCPU" ),
    QLatin1String( "SetFanProfileDGPU" ),
    QLatin1String( "SetFnLockStatus" ),
    QLatin1String( "SetHotkeyAction" ),
    QLatin1String( "SetKeyboardBacklightStatesJSON" ),
    QLatin1String( "SetLightbarPowerLimitPercent" ),
    QLatin1String( "SetLightbarSettingsJSON" ),
    QLatin1String( "SetManualPowerMode" ),
    QLatin1String( "SetModeButtonAction" ),
    QLatin1String( "SetMonitorHistoryHorizon" ),
    QLatin1String( "SetMuxBootMode" ),
    QLatin1String( "SetNVIDIAPowerOffset" ),
    QLatin1String( "SetPowerDeviceSettingsJSON" ),
    QLatin1String( "SetSensorDataCollectionStatus" ),
    QLatin1String( "SetStateMap" ),
    QLatin1String( "SetTempProfile" ),
    QLatin1String( "SetWaterCoolerAutoControl" ),
    QLatin1String( "SetWaterCoolerFanSpeed" ),
    QLatin1String( "SetWaterCoolerLEDColor" ),
    QLatin1String( "SetWaterCoolerPumpVoltage" ),
    QLatin1String( "SetWebcam" ),
    QLatin1String( "TriggerLightbarAnimation" ),
    QLatin1String( "TriggerLightbarNotification" ),
    QLatin1String( "TurnOffWaterCoolerFan" ),
    QLatin1String( "TurnOffWaterCoolerLED" ),
    QLatin1String( "TurnOffWaterCoolerPump" ),
    QLatin1String( "UnregisterPowerRequest" ),
    QLatin1String( "UpdateCustomProfile" )
  };
  if ( std::binary_search( kPolkitMethods.begin(), kPolkitMethods.end(), method ) )
    return 45000;

  // Read-only getters/queries and other non-Polkit methods must accommodate
  // uccd's UID lookup (4 s) + Polkit (5 s) budget (aligned with ucc-cli's
  // 12 s timeout and DBUS_API.md).
  return 12000;
}

void UccdClient::requestMonitoringSnapshot(bool includeControls, std::function<void(QVariantMap)> ready, QObject *context, bool includeWaterCooler)
{
  if (!isConnected()) {
    if (ready) ready({});
    return;
  }
  static const QStringList kBaseNoWc = {
    QStringLiteral("GetFanDataCPU"),
    QStringLiteral("GetFanDataGPU1"),
    QStringLiteral("GetFanDataGPU2"),
    QStringLiteral("GetCpuFrequencyMHz"),
    QStringLiteral("GetCpuPowerValuesJSON"),
    QStringLiteral("GetDGpuInfoValuesJSON"),
    QStringLiteral("GetIGpuInfoValuesJSON"),
    QStringLiteral("GetDisplayBrightness")
  };
  static const QStringList kControlsNoWc = {
    QStringLiteral("GetFanDataCPU"),
    QStringLiteral("GetFanDataGPU1"),
    QStringLiteral("GetFanDataGPU2"),
    QStringLiteral("GetCpuFrequencyMHz"),
    QStringLiteral("GetCpuPowerValuesJSON"),
    QStringLiteral("GetDGpuInfoValuesJSON"),
    QStringLiteral("GetIGpuInfoValuesJSON"),
    QStringLiteral("GetDisplayBrightness"),
    QStringLiteral("GetWebcamSWStatus"),
    QStringLiteral("GetFnLockStatus")
  };
  static const QStringList kBaseMethods = {
    QStringLiteral("GetFanDataCPU"),
    QStringLiteral("GetFanDataGPU1"),
    QStringLiteral("GetFanDataGPU2"),
    QStringLiteral("GetCpuFrequencyMHz"),
    QStringLiteral("GetCpuPowerValuesJSON"),
    QStringLiteral("GetDGpuInfoValuesJSON"),
    QStringLiteral("GetIGpuInfoValuesJSON"),
    QStringLiteral("GetWaterCoolerFanSpeed"),
    QStringLiteral("GetWaterCoolerPumpLevel"),
    QStringLiteral("GetDisplayBrightness")
  };
  static const QStringList kControlMethods = {
    QStringLiteral("GetFanDataCPU"),
    QStringLiteral("GetFanDataGPU1"),
    QStringLiteral("GetFanDataGPU2"),
    QStringLiteral("GetCpuFrequencyMHz"),
    QStringLiteral("GetCpuPowerValuesJSON"),
    QStringLiteral("GetDGpuInfoValuesJSON"),
    QStringLiteral("GetIGpuInfoValuesJSON"),
    QStringLiteral("GetWaterCoolerFanSpeed"),
    QStringLiteral("GetWaterCoolerPumpLevel"),
    QStringLiteral("GetDisplayBrightness"),
    QStringLiteral("GetWebcamSWStatus"),
    QStringLiteral("GetFnLockStatus")
  };
  const QStringList &methods = includeWaterCooler
    ? (includeControls ? kControlMethods : kBaseMethods)
    : (includeControls ? kControlsNoWc : kBaseNoWc);
  readUccdBatch(context ? context : this, methods, std::move(ready));
}

namespace {
template <typename Fn>
void connectWatcherOnce(QDBusPendingCallWatcher *watcher, QObject *owner, Fn &&fn)
{
  if (watcher->isFinished()) {
    QPointer<QDBusPendingCallWatcher> wGuard(watcher);
    QMetaObject::invokeMethod(owner, [wGuard, fn = std::forward<Fn>(fn)]() mutable {
      if (wGuard) fn(wGuard.data());
    }, Qt::QueuedConnection);
  } else {
    QObject::connect(watcher, &QDBusPendingCallWatcher::finished, owner, std::forward<Fn>(fn),
                     Qt::SingleShotConnection);
  }
}

QString serializeStateMapJson( const std::map< std::string, std::string > &entries )
{
  QJsonObject obj;
  for ( const auto &[state, profileId] : entries )
    obj.insert( QString::fromStdString( state ), QString::fromStdString( profileId ) );
  return QString::fromUtf8( QJsonDocument( obj ).toJson( QJsonDocument::Compact ) );
}

} // namespace

void UccdClient::setDisplayBrightnessAsync(int brightness, std::function<void(bool)> ready, QObject *context)
{
  callBoolAsync(
    QStringLiteral("SetDisplayBrightness"),
    { brightness },
    context,
    [ready = std::move(ready)](bool ok, const QString &errMsg) {
      if (!ok && !errMsg.isEmpty())
        qWarning() << "SetDisplayBrightness failed:" << errMsg;
      if (ready) ready(ok);
    });
}

UccdClient::UccdClient( QObject *parent )
  : QObject( parent )
{
  // Watch for uccd appearing or disappearing on the system bus BEFORE checking
  // isServiceRegistered() in connectToDaemon(), eliminating the startup TOCTOU
  // window where a registration event could be missed.
  const ResolvedDbusTarget target = resolveDbusTarget();
  m_serviceWatcher = new QDBusServiceWatcher(
    target.serviceName,
    target.bus(),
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
}

// Internal helpers

void UccdClient::subscribeDbusSignals()
{
  // D-Bus match rules keyed by well-known service/path/interface persist across
  // daemon restarts; track per-signal state to avoid duplicate connects on retry.
  const ResolvedDbusTarget target = resolveDbusTarget();
  auto bus = target.bus();
  if ( !m_dbusSignalsSubscribed[0] )
    m_dbusSignalsSubscribed[0] = bus.connect( target.serviceName, dbusPath(), dbusInterface(),
                                              QStringLiteral( "LightbarSettingsChanged" ), this,
                                              SIGNAL( lightbarSettingsChanged( QString ) ) );
  if ( !m_dbusSignalsSubscribed[1] )
    m_dbusSignalsSubscribed[1] = bus.connect( target.serviceName, dbusPath(), dbusInterface(),
                                              QStringLiteral( "PowerDeviceStatusChanged" ), this,
                                              SIGNAL( powerDeviceStatusChanged( QString ) ) );
  if ( !m_dbusSignalsSubscribed[2] )
    m_dbusSignalsSubscribed[2] = bus.connect( target.serviceName, dbusPath(), dbusInterface(),
                                              QStringLiteral( "PowerPolicyChanged" ), this,
                                              SIGNAL( powerPolicyChanged( QString ) ) );
  if ( !m_dbusSignalsSubscribed[3] )
    m_dbusSignalsSubscribed[3] = bus.connect( target.serviceName, dbusPath(), dbusInterface(),
                                              QStringLiteral( "ProfileChanged" ), this,
                                              SLOT( onProfileChangedSignal( QString, QString, QString ) ) );
  if ( !m_dbusSignalsSubscribed[4] )
    m_dbusSignalsSubscribed[4] = bus.connect( target.serviceName, dbusPath(), dbusInterface(),
                                              QStringLiteral( "PowerStateChanged" ), this,
                                              SLOT( onPowerStateChangedSignal( QString ) ) );
  if ( !m_dbusSignalsSubscribed[5] )
    m_dbusSignalsSubscribed[5] = bus.connect( target.serviceName, dbusPath(), dbusInterface(),
                                              QStringLiteral( "ModeReapplyPendingChanged" ), this,
                                              SIGNAL( modeReapplyPendingChanged( bool ) ) );
  if ( !m_dbusSignalsSubscribed[6] )
    m_dbusSignalsSubscribed[6] = bus.connect( target.serviceName, dbusPath(), dbusInterface(),
                                              QStringLiteral( "WaterCoolerStatusChanged" ), this,
                                              SIGNAL( waterCoolerStatusChanged( QString ) ) );
}

void UccdClient::connectToDaemon()
{
  const bool wasConnected = isConnected();

  // Check if the service actually has an owner on the bus. We intentionally do
  // NOT create a QDBusInterface here: constructing QDBusInterface performs a
  // synchronous Introspect round-trip on the caller (GUI) thread and could
  // auto-activate uccd via D-Bus activation if the service were not running.
  // Async callers dispatch directly via QDBusMessage + QDBusConnection::asyncCall(),
  // while synchronous helpers create m_interface lazily via ensureInterface().
  const ResolvedDbusTarget target = resolveDbusTarget();
  auto bus = target.bus();
  auto *busIface = bus.interface();
  QString destination = target.serviceName;
  if ( !busIface )
  {
    m_connected = false;
    m_destination.clear();
    m_useSessionBus = target.useSession;
    m_interface.reset();  // no interface while disconnected
    qWarning() << "[UccdClient] uccd D-Bus service not registered on the"
               << ( target.useSession ? "session" : "system" ) << "bus";
    return;
  }

  if ( readOnlyPreview )
  {
    // A unique owner cannot activate a replacement daemon during a preview read.
    const QDBusReply< QString > owner = busIface->serviceOwner( destination );
    if ( !owner.isValid() || owner.value().isEmpty() )
    {
      m_connected = false;
      m_destination.clear();
      m_useSessionBus = target.useSession;
      m_interface.reset();  // no interface while disconnected
      qWarning() << "[UccdClient] uccd D-Bus service not registered on the"
                 << ( target.useSession ? "session" : "system" ) << "bus";
      return;
    }
    destination = owner.value();
  }
  else if ( !busIface->isServiceRegistered( destination ) )
  {
    m_connected = false;
    m_destination.clear();
    m_useSessionBus = target.useSession;
    m_interface.reset();  // no interface while disconnected
    qWarning() << "[UccdClient] uccd D-Bus service not registered on the"
               << ( target.useSession ? "session" : "system" ) << "bus";
    return;
  }

  // Drop any cached synchronous interface so a reconnected/new owner gets a fresh one on demand.
  m_interface.reset();
  m_destination = destination;
  m_useSessionBus = target.useSession;
  m_connected = true;

  subscribeDbusSignals();
  if ( !wasConnected )
    emit connectionStatusChanged( true );
}

// D-Bus service watcher slots

void UccdClient::onServiceRegistered( const QString &service )
{
  Q_UNUSED( service )
  qInfo().noquote() << QStringLiteral("[UccdClient] uccd appeared on the %1 bus — reconnecting").arg(m_useSessionBus ? QStringLiteral("session") : QStringLiteral("system"));
  const bool wasConnected = isConnected();
  connectToDaemon();
  if ( !( !wasConnected && m_connected ) )
    emit connectionStatusChanged( m_connected );
}

void UccdClient::onServiceUnregistered( const QString &service )
{
  Q_UNUSED( service )
  qWarning().noquote() << QStringLiteral("[UccdClient] uccd disappeared from the %1 bus").arg(m_useSessionBus ? QStringLiteral("session") : QStringLiteral("system"));
  m_connected = false;
  m_destination.clear();
  m_interface.reset();
  detail::AsyncReadScheduler::instance().cancelQueued();
  emit connectionStatusChanged( false );
}

void UccdClient::onServiceOwnerChanged( const QString &service, const QString &oldOwner, const QString &newOwner )
{
  Q_UNUSED( service )
  if ( !oldOwner.isEmpty() && !newOwner.isEmpty() && oldOwner != newOwner )
  {
    qInfo() << "[UccdClient] uccd bus owner changed" << oldOwner << "->" << newOwner << "— reconnecting";
    detail::AsyncReadScheduler::instance().cancelQueued();
    const bool wasConnected = isConnected();
    connectToDaemon();
    if ( !( !wasConnected && m_connected ) )
      emit connectionStatusChanged( m_connected );
  }
}

bool UccdClient::isConnected() const
{
  return m_connected && !m_destination.isEmpty();
}

QDBusConnection UccdClient::currentBus() const
{
  return m_useSessionBus ? QDBusConnection::sessionBus() : QDBusConnection::systemBus();
}

QDBusInterface *UccdClient::ensureInterface() const
{
  if ( !isConnected() )
    return nullptr;

  if ( !m_interface || !m_interface->isValid() || m_interface->service() != m_destination )
  {
    // Do NOT pass a parent to QDBusInterface - unique_ptr owns its lifetime.
    m_interface = std::make_unique< QDBusInterface >(
      m_destination,
      dbusPath(),
      dbusInterface(),
      currentBus() );
    if ( !m_interface->isValid() )
    {
      qWarning() << "[UccdClient] uccd D-Bus interface not valid:"
                 << m_interface->lastError().message();
      m_interface.reset();
      return nullptr;
    }
  }
  return m_interface.get();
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
template< typename T, typename... Args >
std::optional< T > UccdClient::callMethod( const QString &method, const Args &...args ) const
{
  if ( !mayDispatchUccdMethod( method ) || !isConnected() )
  {
    return std::nullopt;
  }

  QDBusInterface *iface = ensureInterface();
  if ( !iface )
  {
    return std::nullopt;
  }

  const int prevTimeout = iface->timeout();
  iface->setTimeout( methodTimeoutMs( method ) );
  QDBusReply< T > reply = iface->call( method, args... );
  iface->setTimeout( prevTimeout );
  if ( reply.isValid() )
  {
    return reply.value();
  }
  qWarning() << "DBus call failed:" << method << "-" << reply.error().message();
  return std::nullopt;
}

template< typename... Args >
bool UccdClient::callVoidMethod( const QString &method, const Args &...args ) const
{
  if ( !mayDispatchUccdMethod(method) || !isConnected() )
  {
    return false;
  }

  QDBusInterface *iface = ensureInterface();
  if ( !iface )
  {
    return false;
  }

  const int prevTimeout = iface->timeout();
  iface->setTimeout( methodTimeoutMs( method ) );
  QDBusMessage reply = iface->call( method, args... );
  iface->setTimeout( prevTimeout );
  if ( reply.type() != QDBusMessage::ReplyMessage )
  {
    qWarning() << "DBus call failed:" << method << "-" << reply.errorMessage();
    return false;
  }
  return true;
}

// System Information
QJsonObject UccdClient::normalizeSystemInfoJson( QJsonObject object )
{
  // Preserve OEM identity even when a still-running older daemon reports the
  // compatibility alias as its model. This only changes presentation.
  if ( object.value( "sysVendor" ).toString().compare( "MECHREVO", Qt::CaseInsensitive ) == 0 &&
       !object.value( "boardName" ).toString().isEmpty() )
  {
    object["manufacturer"] = "MECHREVO";
    object["laptopModel"] = "MECHREVO " + object.value( "boardName" ).toString();
  }
  return object;
}

std::optional< std::string > UccdClient::getSystemInfoJSON()
{
  if ( auto result = callMethod< QString >( "GetSystemInfoJSON" ) )
  {
    const auto doc = QJsonDocument::fromJson( result->toUtf8() );
    if ( doc.isObject() )
    {
      const auto raw = doc.object();
      const auto normalized = normalizeSystemInfoJson( raw );
      if ( normalized != raw )
        return QJsonDocument( normalized ).toJson( QJsonDocument::Compact ).toStdString();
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
      *errorDetail = m_useSessionBus
        ? QStringLiteral( "The uccd service is not registered on the D-Bus session bus." )
        : QStringLiteral( "The uccd service is not registered on the D-Bus system bus." );
    return DeviceSupportStatus::DaemonUnavailable;
  }

  if ( !mayDispatchUccdMethod( QStringLiteral( "IsDeviceSupported" ) ) )
    return DeviceSupportStatus::DaemonUnavailable;

  QDBusInterface *iface = ensureInterface();
  if ( !iface )
  {
    if ( errorDetail )
      *errorDetail = m_useSessionBus
        ? QStringLiteral( "The uccd service is not registered on the D-Bus session bus." )
        : QStringLiteral( "The uccd service is not registered on the D-Bus system bus." );
    return DeviceSupportStatus::DaemonUnavailable;
  }

  const int prevTimeout = iface->timeout();
  iface->setTimeout( methodTimeoutMs( QStringLiteral( "IsDeviceSupported" ) ) );
  QDBusReply< bool > reply = iface->call( QStringLiteral( "IsDeviceSupported" ) );
  iface->setTimeout( prevTimeout );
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

bool UccdClient::setPowerDeviceSettingsJSON(const std::string &json)
{
  return callMethod<bool>("SetPowerDeviceSettingsJSON",QString::fromStdString(json)).value_or(false);
}
bool UccdClient::scanPowerDevices()
{
  return callMethod<bool>("ScanPowerDevices").value_or(false);
}

bool UccdClient::setLightbarSettingsJSON(const std::string &json)
{
  return callMethod<bool>("SetLightbarSettingsJSON",QString::fromStdString(json)).value_or(false);
}
bool UccdClient::triggerLightbarAnimation(bool force)
{
  return callMethod<bool>("TriggerLightbarAnimation",force).value_or(false);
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

bool UccdClient::setBatchStateMap( const std::map< std::string, std::string > &entries )
{
  return callMethod< bool >( QStringLiteral( "SetBatchStateMap" ), serializeStateMapJson( entries ) ).value_or( false );
}

bool UccdClient::setActiveProfile( const std::string &profileId )
{
  const QString id = QString::fromStdString( profileId );
  return callMethod< bool >( QStringLiteral( "SetActiveProfile" ), id ).value_or( false );
}

QDBusPendingCallWatcher *UccdClient::setActiveProfileAsync(
  const std::string &profileId,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsyncImpl(
    QStringLiteral( "SetActiveProfile" ),
    { QString::fromStdString( profileId ) },
    context,
    std::move( callback ),
    false,
    QStringLiteral( "Daemon rejected profile switch" ) );
}

bool UccdClient::applyProfile( const std::string &profileJSON )
{
  return callMethod< bool >( QStringLiteral( "ApplyProfile" ), QString::fromStdString( profileJSON ) ).value_or( false );
}

QDBusPendingCallWatcher *UccdClient::applyProfileAsync(
  const std::string &profileJSON,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsyncImpl(
    QStringLiteral( "ApplyProfile" ),
    { QString::fromStdString( profileJSON ) },
    context,
    std::move( callback ),
    false,
    QStringLiteral( "Daemon rejected profile apply" ) );
}

QDBusPendingCallWatcher *UccdClient::callBoolAsync(
  const QString &method,
  const QVariantList &args,
  QObject *context,
  std::function< void( bool, const QString & ) > callback,
  bool allowEmptyReply )
{
  return callBoolAsyncImpl( method, args, context, std::move( callback ), allowEmptyReply, QString() );
}

QDBusPendingCallWatcher *UccdClient::callBoolAsyncImpl(
  const QString &method,
  const QVariantList &args,
  QObject *context,
  std::function< void( bool, const QString & ) > callback,
  bool allowEmptyReply,
  const QString &rejectMessage )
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
  if ( !isConnected() )
  {
    if ( callback )
      callback( false, QStringLiteral( "UCC daemon is unavailable" ) );
    return nullptr;
  }

  auto message = QDBusMessage::createMethodCall(
    m_destination,
    dbusPath(),
    dbusInterface(),
    method );
  if ( !args.isEmpty() )
    message.setArguments( args );
  message.setAutoStartService( false );

  QDBusPendingCall pending = currentBus().asyncCall( message, methodTimeoutMs( method ) );
  QObject *owner = context ? context : this;
  auto *watcher = new QDBusPendingCallWatcher( pending, owner );
  QPointer< QObject > guard( owner );
  connectWatcherOnce(
    watcher,
    owner,
    [guard, cb = std::move( callback ), method, allowEmptyReply, rejectMessage]( QDBusPendingCallWatcher *finished ) {
      const QDBusMessage reply = finished->reply();
      finished->deleteLater();
      if ( !guard || !cb )
        return;
      if ( finished->isError() || reply.type() != QDBusMessage::ReplyMessage )
      {
        const QString errMsg = finished->error().isValid() ? finished->error().message() : reply.errorMessage();
        qWarning() << "D-Bus bool call" << method << "failed:" << errMsg;
        cb( false, errMsg );
        return;
      }
      const QVariantList replyArgs = reply.arguments();
      if ( replyArgs.isEmpty() )
      {
        if ( allowEmptyReply )
          cb( true, QString() );
        else
        {
          qWarning() << "D-Bus bool call" << method << "returned an empty reply";
          cb( false, QStringLiteral( "Empty reply for %1" ).arg( method ) );
        }
        return;
      }
      const QVariant &front = replyArgs.front();
      if ( front.metaType().id() != QMetaType::Bool )
      {
        qWarning() << "D-Bus bool call" << method << "returned unexpected non-boolean reply";
        cb( false, QStringLiteral( "Unexpected non-boolean reply for %1" ).arg( method ) );
        return;
      }
      const bool ok = front.toBool();
      cb( ok, ok ? QString() : ( rejectMessage.isEmpty() ? QStringLiteral( "Daemon rejected %1" ).arg( method ) : rejectMessage ) );
    } );
  return watcher;
}

QDBusPendingCallWatcher *UccdClient::callStringAsync(
  const QString &method,
  const QVariantList &args,
  QObject *context,
  std::function< void( const std::optional< std::string > &, const QString & ) > callback )
{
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
  if ( !isConnected() )
  {
    if ( callback )
      callback( std::nullopt, QStringLiteral( "UCC daemon is unavailable" ) );
    return nullptr;
  }

  auto message = QDBusMessage::createMethodCall(
    m_destination,
    dbusPath(),
    dbusInterface(),
    method );
  if ( !args.isEmpty() )
    message.setArguments( args );
  message.setAutoStartService( false );

  QDBusPendingCall pending = currentBus().asyncCall( message, methodTimeoutMs( method ) );
  QObject *owner = context ? context : this;
  auto *watcher = new QDBusPendingCallWatcher( pending, owner );
  QPointer< QObject > guard( owner );
  connectWatcherOnce(
    watcher,
    owner,
    [guard, cb = std::move( callback ), method]( QDBusPendingCallWatcher *finished ) {
      const QDBusMessage reply = finished->reply();
      finished->deleteLater();
      if ( !guard || !cb )
        return;
      if ( finished->isError() || reply.type() != QDBusMessage::ReplyMessage )
      {
        const QString errMsg = finished->error().isValid() ? finished->error().message() : reply.errorMessage();
        qWarning() << "D-Bus string call" << method << "failed:" << errMsg;
        cb( std::nullopt, errMsg );
        return;
      }
      const QVariantList replyArgs = reply.arguments();
      if ( replyArgs.isEmpty() )
      {
        qWarning() << "D-Bus string call" << method << "returned an empty reply";
        cb( std::nullopt, QStringLiteral( "Empty reply for %1" ).arg( method ) );
        return;
      }
      const QVariant &front = replyArgs.front();
      if ( front.metaType().id() != QMetaType::QString )
      {
        qWarning() << "D-Bus string call" << method << "returned unexpected non-string reply";
        cb( std::nullopt, QStringLiteral( "Unexpected non-string reply for %1" ).arg( method ) );
        return;
      }
      cb( front.toString().toStdString(), QString() );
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

QDBusPendingCallWatcher *UccdClient::setBatchStateMapAsync(
  const std::map< std::string, std::string > &entries,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetBatchStateMap" ),
    { serializeStateMapJson( entries ) },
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
  return callStringAsync(
    QStringLiteral( "GetModeButtonAction" ),
    {},
    context,
    std::move( callback ) );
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
  return callStringAsync(
    QStringLiteral( "GetHotkeyActionsJSON" ),
    {},
    context,
    std::move( callback ) );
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

QDBusPendingCallWatcher *UccdClient::getLightbarPowerLimitPercentAsync(
  QObject *context,
  std::function< void( const std::optional< int > &, const QString & ) > callback )
{
  const QString method = QStringLiteral( "GetLightbarPowerLimitPercent" );
  if ( !mayDispatchUccdMethod( method ) )
  {
    if ( callback )
      callback( std::nullopt, QStringLiteral( "Blocked in read-only preview mode" ) );
    return nullptr;
  }
  if ( !isConnected() )
    connectToDaemon();
  if ( !isConnected() )
  {
    if ( callback )
      callback( std::nullopt, QStringLiteral( "UCC daemon is unavailable" ) );
    return nullptr;
  }
  auto message = QDBusMessage::createMethodCall(
    m_destination, dbusPath(), dbusInterface(), method );
  message.setAutoStartService( false );
  QDBusPendingCall pending = currentBus().asyncCall( message, methodTimeoutMs( method ) );
  QObject *owner = context ? context : this;
  auto *watcher = new QDBusPendingCallWatcher( pending, owner );
  QPointer< QObject > guard( owner );
  connectWatcherOnce(
    watcher,
    owner,
    [guard, cb = std::move( callback ), method]( QDBusPendingCallWatcher *finished ) {
      const QDBusMessage reply = finished->reply();
      finished->deleteLater();
      if ( !guard || !cb )
        return;
      if ( finished->isError() || reply.type() != QDBusMessage::ReplyMessage )
      {
        const QString errMsg = finished->error().isValid() ? finished->error().message() : reply.errorMessage();
        cb( std::nullopt, errMsg );
        return;
      }
      const QVariantList replyArgs = reply.arguments();
      if ( replyArgs.isEmpty() )
      {
        cb( std::nullopt, QStringLiteral( "Empty reply for %1" ).arg( method ) );
        return;
      }
      const QVariant &front = replyArgs.front();
      if ( front.metaType().id() != QMetaType::Int )
      {
        cb( std::nullopt, QStringLiteral( "Unexpected non-integer reply for %1" ).arg( method ) );
        return;
      }
      const int val = front.toInt();
      if ( val < 10 || val > 100 )
      {
        cb(
          std::nullopt,
          QStringLiteral( "Lightbar power limit unavailable or out of range (%1) for %2" )
            .arg( val )
            .arg( method ) );
        return;
      }
      cb( val, QString() );
    } );
  return watcher;
}

QDBusPendingCallWatcher *UccdClient::setLightbarPowerLimitPercentAsync(
  int percent,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  return callBoolAsync(
    QStringLiteral( "SetLightbarPowerLimitPercent" ),
    { QVariant::fromValue< qint32 >( percent ) },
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
    std::move( callback ),
    /*allowEmptyReply=*/true );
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
  if ( voltageCode != 0 && voltageCode != 2 && voltageCode != 3 && voltageCode != 4 )
  {
    if ( callback )
    {
      callback( false, QStringLiteral( "Unsupported pump voltage code (allowed: 0, 2, 3, 4; 12V is not supported)" ) );
    }
    return nullptr;
  }
  return callBoolAsync(
    QStringLiteral( "SetWaterCoolerPumpVoltage" ),
    { voltageCode },
    context,
    std::move( callback ) );
}

bool UccdClient::saveCustomProfile( const std::string &profileJSON )
{
  return callMethod< bool >( "SaveCustomProfile", QString::fromStdString( profileJSON ) ).value_or( false );
}

bool UccdClient::deleteCustomProfile( const std::string &profileId )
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

bool UccdClient::setDisplayBrightness( int brightness )
{ return callMethod<bool>("SetDisplayBrightness", brightness).value_or(false); }

bool UccdClient::setWebcamEnabled( bool enabled )
{
  return callMethod< bool >( "SetWebcam", enabled ).value_or( false );
}

// Device Capability Queries
std::optional< bool > UccdClient::getWaterCoolerSupported()
{
  return callMethod< bool >( "GetWaterCoolerSupported" );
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
        const double d = obj["max"].toDouble();
        if ( std::isfinite( d ) && std::trunc( d ) == d
             && d >= static_cast< double >( std::numeric_limits< int >::min() )
             && d <= static_cast< double >( std::numeric_limits< int >::max() ) )
        {
          limits.push_back( static_cast< int >( d ) );
        }
      }
    }
  }
  return limits;
}

std::optional< int > UccdClient::getNVIDIAPowerOffset()
{
  // Read the cTGP offset from the currently active profile
  if ( auto json = callMethod< QString >( QStringLiteral( "GetActiveProfileJSON" ) ) )
  {
    if ( const QJsonDocument doc = QJsonDocument::fromJson( json->toUtf8() ); doc.isObject() )
    {
      const QJsonValue offsetVal = doc.object().value( QStringLiteral( "nvidiaCTGPOffset" ) );
      if ( offsetVal.isDouble() )
      {
        const double d = offsetVal.toDouble();
        if ( std::isfinite( d ) && std::trunc( d ) == d
             && d >= static_cast< double >( std::numeric_limits< int >::min() )
             && d <= static_cast< double >( std::numeric_limits< int >::max() ) )
          return static_cast< int >( d );
      }
    }
  }
  return std::nullopt;
}

bool UccdClient::setKeyboardBacklight( const std::string &config )
{
  return callMethod< bool, QString >( "SetKeyboardBacklightStatesJSON", QString::fromStdString( config ) ).value_or( false );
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

namespace
{
std::optional< int > readFanDataValue( QDBusInterface *iface, const QString &method, const QString &key )
{
  if ( !iface || !iface->isValid() || !mayDispatchUccdMethod( method ) )
    return std::nullopt;

  const int prevTimeout = iface->timeout();
  iface->setTimeout( methodTimeoutMs( method ) );
  const QDBusMessage reply = iface->call( method );
  iface->setTimeout( prevTimeout );
  const QVariantList replyArgs = reply.arguments();
  if ( reply.type() == QDBusMessage::ErrorMessage || replyArgs.isEmpty() )
    return std::nullopt;

  // The adaptor returns QVariantMap (D-Bus a{sv}).
  // Each value in the outer map is a variant wrapping another a{sv}.
  // Demarshall the outer map first.
  const QVariant &outerVariant = replyArgs.front();
  const QVariantMap outerMap = outerVariant.canConvert< QDBusArgument >()
    ? qdbus_cast< QVariantMap >( outerVariant.value< QDBusArgument >() )
    : outerVariant.toMap();
  const auto outerIt = outerMap.constFind( key );
  if ( outerIt == outerMap.constEnd() )
    return std::nullopt;

  // The inner value is a variant containing a QDBusArgument for the nested a{sv}.
  const QVariant &innerVariant = outerIt.value();
  const QVariantMap innerMap = innerVariant.canConvert< QDBusArgument >()
    ? qdbus_cast< QVariantMap >( innerVariant.value< QDBusArgument >() )
    : innerVariant.toMap();

  const auto dataIt = innerMap.constFind( QStringLiteral( "data" ) );
  if ( dataIt == innerMap.constEnd() )
    return std::nullopt;

  const QVariant &dataVal = dataIt.value();
  if ( !dataVal.isValid() || dataVal.isNull() || dataVal.metaType().id() == QMetaType::Bool )
    return std::nullopt;

  bool ok = false;
  int value = -1;
  const int typeId = dataVal.metaType().id();
  if ( typeId == QMetaType::Double || typeId == QMetaType::Float )
  {
    const double d = dataVal.toDouble( &ok );
    if ( !ok || !std::isfinite( d ) || d < 0.0
         || d > static_cast< double >( std::numeric_limits< int >::max() ) )
      return std::nullopt;
    value = static_cast< int >( std::lround( d ) );
  }
  else
  {
    const qint64 v64 = dataVal.toLongLong( &ok );
    if ( !ok || v64 < 0 || v64 > static_cast< qint64 >( std::numeric_limits< int >::max() ) )
      return std::nullopt;
    value = static_cast< int >( v64 );
  }

  // Treat entries with a zero or invalid timestamp as missing data
  if ( const auto tsIt = innerMap.constFind( QStringLiteral( "timestamp" ) ); tsIt != innerMap.constEnd() )
  {
    if ( tsIt.value().metaType().id() == QMetaType::Bool )
      return std::nullopt;
    bool tsOk = false;
    const qint64 ts = tsIt.value().toLongLong( &tsOk );
    if ( !tsOk || ts <= 0 )
    {
      // Silently treat as missing data - this is normal during startup
      // before fan monitoring worker has collected initial readings
      return std::nullopt;
    }
  }

  return ( value >= 0 ) ? std::optional< int >( value ) : std::nullopt;
}

std::optional< QJsonObject > readJsonObject( QDBusInterface *iface, const QString &method )
{
  if ( !iface || !iface->isValid() || !mayDispatchUccdMethod( method ) )
    return std::nullopt;

  const int prevTimeout = iface->timeout();
  iface->setTimeout( methodTimeoutMs( method ) );
  const QDBusMessage reply = iface->call( method );
  iface->setTimeout( prevTimeout );
  const QVariantList replyArgs = reply.arguments();
  if ( reply.type() == QDBusMessage::ErrorMessage || replyArgs.isEmpty() )
    return std::nullopt;

  const QJsonDocument doc = QJsonDocument::fromJson( replyArgs.front().toString().toUtf8() );
  if ( !doc.isObject() )
    return std::nullopt;
  return doc.object();
}

std::optional< int > readJsonInt( QDBusInterface *iface, const QString &method, const QString &key,
                                  bool allowNegative = false )
{
  const auto obj = readJsonObject( iface, method );
  if ( !obj )
    return std::nullopt;

  const QJsonValue v = obj->value( key );
  if ( !v.isDouble() )
    return std::nullopt;

  const double d = v.toDouble();
  if ( !std::isfinite( d ) || std::trunc( d ) != d )
    return std::nullopt;

  if ( d < static_cast< double >( std::numeric_limits< int >::min() )
       || d > static_cast< double >( std::numeric_limits< int >::max() ) )
    return std::nullopt;

  const int val = static_cast< int >( d );
  return ( allowNegative || val >= 0 ) ? std::optional< int >( val ) : std::nullopt;
}

std::optional< double > readJsonDouble( QDBusInterface *iface, const QString &method, const QString &key )
{
  const auto obj = readJsonObject( iface, method );
  if ( !obj )
    return std::nullopt;

  const QJsonValue v = obj->value( key );
  if ( !v.isDouble() )
    return std::nullopt;

  const double val = v.toDouble();
  return ( std::isfinite( val ) && val >= 0.0 ) ? std::optional< double >( val ) : std::nullopt;
}

} // namespace

// System Monitoring implementations
std::optional< int > UccdClient::getCpuTemperature()
{
  return readFanDataValue( ensureInterface(), "GetFanDataCPU", "temp" );
}

std::optional< double > UccdClient::getCpuPower()
{
  return readJsonDouble( ensureInterface(), "GetCpuPowerValuesJSON", "powerDraw" );
}

// Extended discrete GPU metrics

std::optional< int > UccdClient::getDGpuGrClockOffsetMHz()
{
  auto v = readJsonInt( ensureInterface(), QStringLiteral( "GetDGpuInfoValuesJSON" ), QStringLiteral( "grClockOffsetMHz" ), true );
  return ( v && *v != -999 ) ? v : std::nullopt;
}

std::optional< int > UccdClient::getDGpuMemClockOffsetMHz()
{
  auto v = readJsonInt( ensureInterface(), QStringLiteral( "GetDGpuInfoValuesJSON" ), QStringLiteral( "memClockOffsetMHz" ), true );
  return ( v && *v != -999 ) ? v : std::nullopt;
}

std::optional< int > UccdClient::getFanSpeedRPM()
{
  return readFanDataValue( ensureInterface(), QStringLiteral( "GetFanDataCPU" ), QStringLiteral( "realRpm" ) );
}

std::optional< int > UccdClient::getGpuFanSpeedRPM()
{
  auto gpu1 = readFanDataValue( ensureInterface(), QStringLiteral( "GetFanDataGPU1" ), QStringLiteral( "realRpm" ) );
  auto gpu2 = readFanDataValue( ensureInterface(), QStringLiteral( "GetFanDataGPU2" ), QStringLiteral( "realRpm" ) );

  if ( gpu1 && gpu2 )
  {
    return std::midpoint( *gpu1, *gpu2 );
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
  return readFanDataValue( ensureInterface(), "GetFanDataCPU", "speed" );
}

std::optional< int > UccdClient::getGpuFanSpeedPercent()
{
  auto gpu1 = readFanDataValue( ensureInterface(), "GetFanDataGPU1", "speed" );
  auto gpu2 = readFanDataValue( ensureInterface(), "GetFanDataGPU2", "speed" );

  if ( gpu1 && gpu2 )
  {
    return std::midpoint( *gpu1, *gpu2 );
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
  if ( voltageCode != 0 && voltageCode != 2 && voltageCode != 3 && voltageCode != 4 )
  {
    return false;
  }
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

} // namespace ucc
