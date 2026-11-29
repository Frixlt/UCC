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

#include "SystemMonitor.hpp"
#include "AsyncRead.hpp"
#include <QPointer>
#include "CommonTypes.hpp"
#include <QDebug>
#include <QJsonDocument>
#include <QJsonObject>
#include <QJsonArray>
#include <QDBusArgument>
#include <algorithm>
#include <cmath>
#include <limits>

namespace ucc
{

SystemMonitor::SystemMonitor( UccdClient *client, QObject *parent )
  : QObject( parent )
  , m_ownedClient( client ? nullptr : std::make_unique< UccdClient >( nullptr ) )
  , m_client( client ? client : m_ownedClient.get() )
  , m_updateTimer( new QTimer( this ) )
{
  // Refresh visible metrics every two seconds; all bus reads are asynchronous.
  connect( m_updateTimer, &QTimer::timeout, this, &SystemMonitor::updateMetrics );
  m_updateTimer->setInterval( 2000 );

  // Load charging capabilities (these don't change at runtime)
  initializeChargingState();

  // Re-init charging capabilities if uccd wasn't running at startup
  connect( m_client, &UccdClient::connectionStatusChanged,
           this, [this]( bool connected ) {
    if ( connected )
    {
      qInfo() << "[SystemMonitor] uccd reconnected — reinitialising charging state";
      initializeChargingState();
      refreshAll();
    }
    else
    {
      ++m_monitorGeneration;
      m_metricsPending = false;
      resetMetrics();
    }
  } );

  // Timer will be started when monitoring becomes active
}

SystemMonitor::~SystemMonitor()
{
  if ( m_updateTimer )
    m_updateTimer->stop();
}

namespace {
QVariantMap decodeMap(const QVariant &value) {
  return value.canConvert<QDBusArgument>()
    ? qdbus_cast<QVariantMap>(value.value<QDBusArgument>()) : value.toMap();
}
int fanValue(const QVariant &value, const QString &key) {
  const auto inner = decodeMap(decodeMap(value).value(key));
  return inner.value("timestamp").toLongLong() > 0 ? inner.value("data", -1).toInt() : -1;
}
}

void SystemMonitor::updateMetrics()
{
  if (!m_monitoringActive || m_metricsPending) return;
  m_metricsPending = true;
  const auto generation = m_monitorGeneration;
  const bool controls = !m_controlsAge.isValid() || m_controlsAge.elapsed() >= 10000;
  if (controls) m_controlsAge.restart();
  const auto brightnessRevision = m_brightnessRevision;
  const auto webcamRevision = m_webcamRevision;
  const auto fnLockRevision = m_fnLockRevision;
  QPointer<SystemMonitor> self(this);
  m_client->requestMonitoringSnapshot(controls, [this, self, generation, brightnessRevision, webcamRevision, fnLockRevision](const QVariantMap &snapshot) {
    if (!self) return;
    if (generation != m_monitorGeneration) return;
    m_metricsPending = false;
    if (!m_monitoringActive || snapshot.isEmpty()) return;
    applyMonitoringSnapshot(
      snapshot,
      !m_brightnessPending && brightnessRevision == m_brightnessRevision,
      !m_webcamPending && webcamRevision == m_webcamRevision,
      !m_fnLockPending && fnLockRevision == m_fnLockRevision);
  }, this);
}

void SystemMonitor::resetMetrics()
{
  const auto setText = [this](QString &field, const QString &value, auto changed) {
    if (field != value) { field = value; (this->*changed)(); }
  };
  const auto setInt = [this](int &field, int value, auto changed) {
    if (field != value) { field = value; (this->*changed)(); }
  };
  const QString dash = QStringLiteral("--");
  setText(m_cpuUsage, dash, &SystemMonitor::cpuUsageChanged);
  setText(m_cpuTemp, dash, &SystemMonitor::cpuTempChanged);
  setText(m_cpuFrequency, dash, &SystemMonitor::cpuFrequencyChanged);
  setText(m_cpuPower, dash, &SystemMonitor::cpuPowerChanged);
  setText(m_gpuTemp, dash, &SystemMonitor::gpuTempChanged);
  setText(m_gpuFrequency, dash, &SystemMonitor::gpuFrequencyChanged);
  setText(m_gpuPower, dash, &SystemMonitor::gpuPowerChanged);
  setText(m_iGpuFrequency, dash, &SystemMonitor::iGpuFrequencyChanged);
  setText(m_iGpuPower, dash, &SystemMonitor::iGpuPowerChanged);
  setText(m_iGpuTemp, dash, &SystemMonitor::iGpuTempChanged);
  setText(m_fanSpeed, dash, &SystemMonitor::fanSpeedChanged);
  setText(m_gpuFanSpeed, dash, &SystemMonitor::gpuFanSpeedChanged);
  setInt(m_cpuFanRpm, -1, &SystemMonitor::cpuFanRpmChanged);
  setInt(m_gpuFanRpm, -1, &SystemMonitor::gpuFanRpmChanged);
  setInt(m_dGpuComputeUtil, -1, &SystemMonitor::dGpuComputeUtilChanged);
  setInt(m_dGpuMemoryUtil, -1, &SystemMonitor::dGpuMemoryUtilChanged);
  setInt(m_dGpuPstate, -1, &SystemMonitor::dGpuPstateChanged);
  setInt(m_dGpuGrClockOffset, std::numeric_limits<int>::min(), &SystemMonitor::dGpuGrClockOffsetChanged);
  setInt(m_dGpuMemClockOffset, std::numeric_limits<int>::min(), &SystemMonitor::dGpuMemClockOffsetChanged);
  if (m_cpuPl1W != -1 || m_cpuPl2W != -1 || m_cpuPl4W != -1 ||
      m_cpuTccLimitC != -1 || !m_cpuPmscMode.isEmpty()) {
    m_cpuPl1W = -1;
    m_cpuPl2W = -1;
    m_cpuPl4W = -1;
    m_cpuTccLimitC = -1;
    m_cpuPmscMode.clear();
    emit cpuLimitsChanged();
  }
  if (m_dGpuCtgpW != -1 || m_dGpuDynamicBoostW != -1) {
    m_dGpuCtgpW = -1;
    m_dGpuDynamicBoostW = -1;
    emit dGpuLimitsChanged();
  }
  setText(m_waterCoolerFanSpeed, dash, &SystemMonitor::waterCoolerFanSpeedChanged);
  setText(m_waterCoolerPumpLevel, dash, &SystemMonitor::waterCoolerPumpLevelChanged);
  emit metricsUpdated();
}

void SystemMonitor::applyMonitoringSnapshot( const QVariantMap &snapshot,
                                             bool allowBrightnessUpdate,
                                             bool allowWebcamUpdate,
                                             bool allowFnLockUpdate )
{
  if ( snapshot.isEmpty() )
    return;

  const auto json = [&snapshot](const QString &method) {
    return QJsonDocument::fromJson(snapshot.value(method).toString().toUtf8()).object();
  };
  const auto numeric = [](const QJsonObject &object, const char *key) {
    const auto value = object.value(QLatin1String(key));
    if (!value.isDouble()) return -1.0;
    const double d = value.toDouble();
    return std::isfinite(d) ? d : -1.0;
  };
  const auto optionalPositiveInt = [](const QJsonObject &object, const char *key) -> int {
    const auto value = object.value(QLatin1String(key));
    if (!value.isDouble()) return -1;
    const double d = value.toDouble();
    if (!std::isfinite(d) || d <= 0.0 || d > static_cast<double>(std::numeric_limits<int>::max()))
      return -1;
    const int iv = qRound(d);
    return iv > 0 ? iv : -1;
  };
  const auto optionalNonNegInt = [](const QJsonObject &object, const char *key) -> int {
    const auto value = object.value(QLatin1String(key));
    if (!value.isDouble()) return -1;
    const double d = value.toDouble();
    if (!std::isfinite(d) || d < 0.0 || d > static_cast<double>(std::numeric_limits<int>::max()))
      return -1;
    const int iv = qRound(d);
    return iv >= 0 ? iv : -1;
  };
  const auto optionalJsonInt = [](const QJsonObject &object, const char *key, int defaultValue) -> int {
    const auto value = object.value(QLatin1String(key));
    if (!value.isDouble()) return defaultValue;
    const double d = value.toDouble();
    if (!std::isfinite(d) ||
        d < static_cast<double>(std::numeric_limits<int>::min()) ||
        d > static_cast<double>(std::numeric_limits<int>::max()))
      return defaultValue;
    return qRound(d);
  };
  const auto parsePmscMode = [](const QJsonObject &object) -> QString {
    const auto value = object.value(QStringLiteral("pmscMode"));
    if (!value.isString()) return QString();
    const QString mode = value.toString().trimmed().toLower();
    if (mode == QLatin1String("office") || mode == QLatin1String("gaming") ||
        mode == QLatin1String("turbo") || mode == QLatin1String("custom"))
      return mode;
    return QString();
  };
  const auto fallback = [](double first, double second) {
    return (std::isfinite(first) && first >= 0) ? first : second;
  };
  const auto formatted = [](double value, const QString &unit, int precision = 0) {
    return (!std::isfinite(value) || value < 0) ? QString("--") : QString::number(value, 'f', precision) + unit;
  };
  const auto setText = [this](QString &field, const QString &value, auto changed) {
    if (field != value) { field = value; (this->*changed)(); }
  };
  const auto setInt = [this](int &field, int value, auto changed) {
    if (field != value) { field = value; (this->*changed)(); }
  };
  const auto cpuFan = snapshot.value("GetFanDataCPU");
  const auto gpuFan1Data = snapshot.value("GetFanDataGPU1");
  const auto gpuFan2Data = snapshot.value("GetFanDataGPU2");
  const int gpu1 = fanValue(gpuFan1Data, "speed");
  const int gpu2 = fanValue(gpuFan2Data, "speed");
  const int gpuFan = gpu1 < 0 ? gpu2 : gpu2 < 0 ? gpu1 : (gpu1 + gpu2) / 2;
  const int cpuRpmVal = fanValue(cpuFan, "realRpm");
  const int gpu1Rpm = fanValue(gpuFan1Data, "realRpm");
  const int gpu2Rpm = fanValue(gpuFan2Data, "realRpm");
  const int gpuRpmVal = gpu1Rpm < 0 ? gpu2Rpm : gpu2Rpm < 0 ? gpu1Rpm : (gpu1Rpm + gpu2Rpm) / 2;
  const int cpuTempVal = fanValue(cpuFan, "temp");
  if (snapshot.contains("GetFanDataCPU") && (cpuTempVal >= 0 || m_cpuTemp == "--"))
    setText(m_cpuTemp, formatted(cpuTempVal, "°C"), &SystemMonitor::cpuTempChanged);
  if (snapshot.contains("GetCpuFrequencyMHz"))
    setText(m_cpuFrequency, formatted(snapshot.value("GetCpuFrequencyMHz",-1).toInt()," MHz"), &SystemMonitor::cpuFrequencyChanged);

  if (snapshot.contains("GetCpuPowerValuesJSON")) {
    const auto cpu = json("GetCpuPowerValuesJSON");
    setText(m_cpuPower, formatted(numeric(cpu,"powerDraw")," W",1), &SystemMonitor::cpuPowerChanged);

    // Live EC CPU power limits / TCC / PMSC mode (optional fields in GetCpuPowerValuesJSON)
    const int newPl1W = optionalPositiveInt(cpu, "pl1W");
    const int newPl2W = optionalPositiveInt(cpu, "pl2W");
    const int newPl4W = optionalPositiveInt(cpu, "pl4W");
    const int newTccLimitC = optionalPositiveInt(cpu, "tccLimitC");
    const QString newPmscMode = parsePmscMode(cpu);
    if (newPl1W != m_cpuPl1W || newPl2W != m_cpuPl2W || newPl4W != m_cpuPl4W ||
        newTccLimitC != m_cpuTccLimitC || newPmscMode != m_cpuPmscMode) {
      m_cpuPl1W = newPl1W;
      m_cpuPl2W = newPl2W;
      m_cpuPl4W = newPl4W;
      m_cpuTccLimitC = newTccLimitC;
      m_cpuPmscMode = newPmscMode;
      emit cpuLimitsChanged();
    }
  }

  if (snapshot.contains("GetDGpuInfoValuesJSON")) {
    const auto gpu = json("GetDGpuInfoValuesJSON");
    constexpr int kClockOffsetUnavailable = std::numeric_limits<int>::min();
    const auto parseClockOffset = [&](const char *key) -> int {
      const int val = optionalJsonInt(gpu, key, kClockOffsetUnavailable);
      return val == -999 ? kClockOffsetUnavailable : val;
    };
    setText(m_gpuTemp, formatted(numeric(gpu,"temp"),"°C"), &SystemMonitor::gpuTempChanged);
    setText(m_gpuFrequency, formatted(fallback(numeric(gpu,"coreFrequency"),numeric(gpu,"coreFreq"))," MHz"), &SystemMonitor::gpuFrequencyChanged);
    setText(m_gpuPower, formatted(numeric(gpu,"powerDraw")," W",1), &SystemMonitor::gpuPowerChanged);
    setInt(m_dGpuComputeUtil, optionalJsonInt(gpu, "computeUtilPct", -1), &SystemMonitor::dGpuComputeUtilChanged);
    setInt(m_dGpuMemoryUtil, optionalJsonInt(gpu, "memoryUtilPct", -1), &SystemMonitor::dGpuMemoryUtilChanged);
    setInt(m_dGpuPstate, optionalJsonInt(gpu, "currentPstate", -1), &SystemMonitor::dGpuPstateChanged);
    setInt(m_dGpuGrClockOffset, parseClockOffset("grClockOffsetMHz"), &SystemMonitor::dGpuGrClockOffsetChanged);
    setInt(m_dGpuMemClockOffset, parseClockOffset("memClockOffsetMHz"), &SystemMonitor::dGpuMemClockOffsetChanged);

    // Live EC dGPU cTGP / Dynamic Boost (optional fields in GetDGpuInfoValuesJSON)
    const int newCtgpW = optionalPositiveInt(gpu, "ctgpW");
    const int newDynamicBoostW = optionalNonNegInt(gpu, "dynamicBoostW");
    if (newCtgpW != m_dGpuCtgpW || newDynamicBoostW != m_dGpuDynamicBoostW) {
      m_dGpuCtgpW = newCtgpW;
      m_dGpuDynamicBoostW = newDynamicBoostW;
      emit dGpuLimitsChanged();
    }
  }

  if (snapshot.contains("GetIGpuInfoValuesJSON")) {
    const auto igpu = json("GetIGpuInfoValuesJSON");
    setText(m_iGpuFrequency, formatted(numeric(igpu,"coreFrequency")," MHz"), &SystemMonitor::iGpuFrequencyChanged);
    setText(m_iGpuPower, formatted(numeric(igpu,"powerDraw")," W",1), &SystemMonitor::iGpuPowerChanged);
    setText(m_iGpuTemp, formatted(numeric(igpu,"temp"),"°C"), &SystemMonitor::iGpuTempChanged);
  }

  const int cpuSpeedVal = fanValue(cpuFan, "speed");
  if (snapshot.contains("GetFanDataCPU") && (cpuSpeedVal >= 0 || m_fanSpeed == "--"))
    setText(m_fanSpeed, formatted(cpuSpeedVal, " %"), &SystemMonitor::fanSpeedChanged);
  if ((snapshot.contains("GetFanDataGPU1") || snapshot.contains("GetFanDataGPU2")) && (gpuFan >= 0 || m_gpuFanSpeed == "--"))
    setText(m_gpuFanSpeed, formatted(gpuFan, " %"), &SystemMonitor::gpuFanSpeedChanged);
  if (snapshot.contains("GetFanDataCPU"))
    setInt(m_cpuFanRpm, cpuRpmVal, &SystemMonitor::cpuFanRpmChanged);
  if (snapshot.contains("GetFanDataGPU1") || snapshot.contains("GetFanDataGPU2"))
    setInt(m_gpuFanRpm, gpuRpmVal, &SystemMonitor::gpuFanRpmChanged);

  if (snapshot.contains("GetWaterCoolerFanSpeed")) {
    const int wcSpeed = snapshot.value("GetWaterCoolerFanSpeed", -1).toInt();
    setText(m_waterCoolerFanSpeed, formatted(wcSpeed, " %"), &SystemMonitor::waterCoolerFanSpeedChanged);
  }
  if (snapshot.contains("GetWaterCoolerPumpLevel")) {
    const int pump = snapshot.value("GetWaterCoolerPumpLevel", -1).toInt();
    const QStringList levels = {"High", "Max", "Low", "Med", "Off"};
    const QString lvl = levels.value(pump, "--");
    setText(m_waterCoolerPumpLevel, lvl, &SystemMonitor::waterCoolerPumpLevelChanged);
  }
  if (allowBrightnessUpdate && snapshot.contains("GetDisplayBrightness"))
    setInt(m_displayBrightness, snapshot.value("GetDisplayBrightness").toInt(), &SystemMonitor::displayBrightnessChanged);
  if (allowWebcamUpdate && snapshot.contains("GetWebcamSWStatus")) {
    const bool value = snapshot.value("GetWebcamSWStatus").toBool();
    if (value != m_webcamEnabled) { m_webcamEnabled = value; emit webcamEnabledChanged(); }
  }
  if (allowFnLockUpdate && snapshot.contains("GetFnLockStatus")) {
    const bool value = snapshot.value("GetFnLockStatus").toBool();
    if (value != m_fnLock) { m_fnLock = value; emit fnLockChanged(); }
  }
  emit metricsUpdated();
}

void SystemMonitor::setDisplayBrightness( int brightness )
{
  m_queuedBrightness = std::clamp(brightness, 0, 100);
  if (m_brightnessPending) return;
  const int target = m_queuedBrightness;
  m_queuedBrightness = -1;
  m_brightnessPending = true;
  ++m_brightnessRevision;
  QPointer<SystemMonitor> self(this);
  m_client->setDisplayBrightnessAsync(target, [this, self, target](bool success) {
    if (!self) return;
    m_brightnessPending = false;
    if (success) m_displayBrightness = target;
    if (m_queuedBrightness >= 0 && m_queuedBrightness != target) {
      setDisplayBrightness(m_queuedBrightness);
      return;
    }
    m_queuedBrightness = -1;
    emit displayBrightnessChanged();
  }, this);
}

void SystemMonitor::setWebcamEnabled( bool enabled )
{
  m_queuedWebcamEnabled = enabled;
  if ( m_webcamPending ) return;
  const bool target = *m_queuedWebcamEnabled;
  m_queuedWebcamEnabled.reset();
  m_webcamPending = true;
  ++m_webcamRevision;
  QPointer< SystemMonitor > self( this );
  m_client->setWebcamEnabledAsync( target, this, [this, self, target]( bool ok, const QString & ) {
    if ( !self )
      return;
    m_webcamPending = false;
    if ( ok )
      m_webcamEnabled = target;
    if ( m_queuedWebcamEnabled.has_value() && *m_queuedWebcamEnabled != target )
    {
      const bool next = *m_queuedWebcamEnabled;
      m_queuedWebcamEnabled.reset();
      setWebcamEnabled( next );
      return;
    }
    m_queuedWebcamEnabled.reset();
    emit webcamEnabledChanged();
  } );
}

void SystemMonitor::setFnLock( bool enabled )
{
  m_queuedFnLock = enabled;
  if ( m_fnLockPending ) return;
  const bool target = *m_queuedFnLock;
  m_queuedFnLock.reset();
  m_fnLockPending = true;
  ++m_fnLockRevision;
  QPointer< SystemMonitor > self( this );
  m_client->setFnLockAsync( target, this, [this, self, target]( bool ok, const QString & ) {
    if ( !self )
      return;
    m_fnLockPending = false;
    if ( ok )
      m_fnLock = target;
    if ( m_queuedFnLock.has_value() && *m_queuedFnLock != target )
    {
      const bool next = *m_queuedFnLock;
      m_queuedFnLock.reset();
      setFnLock( next );
      return;
    }
    m_queuedFnLock.reset();
    emit fnLockChanged();
  } );
}

void SystemMonitor::refreshAll()
{
  updateMetrics();
}

// =====================================================================
//  Charging - one-time initialization
// =====================================================================

void SystemMonitor::initializeChargingState()
{
  QPointer< SystemMonitor > self( this );
  readUccdBatch( this,
    { QStringLiteral( "GetChargingProfilesAvailable" ),
      QStringLiteral( "GetCurrentChargingProfile" ),
      QStringLiteral( "GetChargingPrioritiesAvailable" ),
      QStringLiteral( "GetCurrentChargingPriority" ),
      QStringLiteral( "GetChargeEndAvailableThresholds" ),
      QStringLiteral( "GetChargeStartThreshold" ),
      QStringLiteral( "GetChargeEndThreshold" ),
      QStringLiteral( "GetChargeType" ) },
    [this, self]( const QVariantMap &data ) {
      if ( !self )
        return;

      if ( data.contains( QStringLiteral( "GetChargingProfilesAvailable" ) ) )
      {
        if ( QJsonDocument doc = QJsonDocument::fromJson( data.value( QStringLiteral( "GetChargingProfilesAvailable" ) ).toString().toUtf8() );
             doc.isArray() )
        {
          QStringList profiles;
          for ( const auto &v : doc.array() )
            profiles << v.toString();
          if ( m_chargingProfilesAvailable != profiles )
          {
            m_chargingProfilesAvailable = profiles;
            emit chargingProfilesAvailableChanged();
          }
        }
      }

      if ( data.contains( QStringLiteral( "GetCurrentChargingProfile" ) ) )
      {
        if ( QString p = data.value( QStringLiteral( "GetCurrentChargingProfile" ) ).toString();
             m_currentChargingProfile != p )
        {
          m_currentChargingProfile = p;
          emit currentChargingProfileChanged();
        }
      }

      if ( data.contains( QStringLiteral( "GetChargingPrioritiesAvailable" ) ) )
      {
        if ( QJsonDocument doc = QJsonDocument::fromJson( data.value( QStringLiteral( "GetChargingPrioritiesAvailable" ) ).toString().toUtf8() );
             doc.isArray() )
        {
          QStringList priorities;
          for ( const auto &v : doc.array() )
            priorities << v.toString();
          if ( m_chargingPrioritiesAvailable != priorities )
          {
            m_chargingPrioritiesAvailable = priorities;
            emit chargingPrioritiesAvailableChanged();
          }
        }
      }

      if ( data.contains( QStringLiteral( "GetCurrentChargingPriority" ) ) )
      {
        if ( QString p = data.value( QStringLiteral( "GetCurrentChargingPriority" ) ).toString();
             m_currentChargingPriority != p )
        {
          m_currentChargingPriority = p;
          emit currentChargingPriorityChanged();
        }
      }

      bool thresholdsAvail = false;
      if ( data.contains( QStringLiteral( "GetChargeEndAvailableThresholds" ) ) )
      {
        if ( QJsonDocument doc = QJsonDocument::fromJson( data.value( QStringLiteral( "GetChargeEndAvailableThresholds" ) ).toString().toUtf8() );
             doc.isArray() and not doc.array().isEmpty() )
          thresholdsAvail = true;
      }
      if ( m_chargeThresholdsAvailable != thresholdsAvail )
      {
        m_chargeThresholdsAvailable = thresholdsAvail;
        emit chargeThresholdsAvailableChanged();
      }

      if ( m_chargeThresholdsAvailable )
      {
        if ( data.contains( QStringLiteral( "GetChargeStartThreshold" ) ) )
        {
          const int val = data.value( QStringLiteral( "GetChargeStartThreshold" ) ).toInt();
          if ( m_chargeStartThreshold != val )
          {
            m_chargeStartThreshold = val;
            emit chargeStartThresholdChanged();
          }
        }

        if ( data.contains( QStringLiteral( "GetChargeEndThreshold" ) ) )
        {
          const int val = data.value( QStringLiteral( "GetChargeEndThreshold" ) ).toInt();
          if ( m_chargeEndThreshold != val )
          {
            m_chargeEndThreshold = val;
            emit chargeEndThresholdChanged();
          }
        }

        if ( data.contains( QStringLiteral( "GetChargeType" ) ) )
        {
          if ( QString t = data.value( QStringLiteral( "GetChargeType" ) ).toString(); m_chargeType != t )
          {
            m_chargeType = t;
            emit chargeTypeChanged();
          }
        }
      }
    } );
}

// =====================================================================
//  Charging - setters
// =====================================================================

void SystemMonitor::setCurrentChargingProfile( const QString &profile )
{
  QPointer< SystemMonitor > self( this );
  m_client->setChargingProfileAsync( profile.toStdString(), this, [this, self, profile]( bool ok, const QString & ) {
    if ( !self )
      return;
    if ( ok )
      m_currentChargingProfile = profile;
    emit currentChargingProfileChanged();
  } );
}

void SystemMonitor::setCurrentChargingPriority( const QString &priority )
{
  QPointer< SystemMonitor > self( this );
  m_client->setChargingPriorityAsync( priority.toStdString(), this, [this, self, priority]( bool ok, const QString & ) {
    if ( !self )
      return;
    if ( ok )
      m_currentChargingPriority = priority;
    emit currentChargingPriorityChanged();
  } );
}

void SystemMonitor::setChargeStartThreshold( int value )
{
  QPointer< SystemMonitor > self( this );
  m_client->setChargeStartThresholdAsync( value, this, [this, self, value]( bool ok, const QString & ) {
    if ( !self )
      return;
    if ( ok )
      m_chargeStartThreshold = value;
    emit chargeStartThresholdChanged();
  } );
}

void SystemMonitor::setChargeEndThreshold( int value )
{
  QPointer< SystemMonitor > self( this );
  m_client->setChargeEndThresholdAsync( value, this, [this, self, value]( bool ok, const QString & ) {
    if ( !self )
      return;
    if ( ok )
      m_chargeEndThreshold = value;
    emit chargeEndThresholdChanged();
  } );
}

void SystemMonitor::setChargeType( const QString &type )
{
  QPointer< SystemMonitor > self( this );
  m_client->setChargeTypeAsync( type.toStdString(), this, [this, self, type]( bool ok, const QString & ) {
    if ( !self )
      return;
    if ( ok )
      m_chargeType = type;
    emit chargeTypeChanged();
  } );
}

void SystemMonitor::setMonitoringActive( bool active )
{
  if ( m_monitoringActive != active )
  {
    ++m_monitorGeneration;
    m_metricsPending = false;
    m_monitoringActive = active;
    emit monitoringActiveChanged();

    if ( active )
    {
      qDebug() << "[SystemMonitor] Starting asynchronous monitoring at 2000ms";
      updateMetrics();
      m_updateTimer->start();
      qDebug() << "[SystemMonitor] Timer started, first update in 2000ms. Timer active:" << m_updateTimer->isActive();
    }
    else
    {
      // Stop monitoring
      qDebug() << "[SystemMonitor] Stopping monitoring";
      m_updateTimer->stop();
    }
  }
}

} // namespace ucc
