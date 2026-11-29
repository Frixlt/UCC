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
#include <QDebug>
#include <QJsonDocument>
#include <QJsonObject>
#include <QJsonArray>
#include <QDBusArgument>
#include <algorithm>
#include <array>
#include <cmath>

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
      ++m_controlWriteGen;
      m_metricsPending = false;
      m_brightnessPending = m_webcamPending = m_fnLockPending = false;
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
int fanMapValue(const QVariantMap &fanMap, const QString &key) {
  const auto it = fanMap.constFind(key);
  if (it == fanMap.constEnd()) return -1;
  const auto inner = decodeMap(it.value());
  return inner.value(QStringLiteral("timestamp")).toLongLong() > 0
    ? inner.value(QStringLiteral("data"), -1).toInt()
    : -1;
}
}

void SystemMonitor::updateMetrics()
{
  if (!m_monitoringActive || m_metricsPending) return;
  m_metricsPending = true;
  const auto generation = m_monitorGeneration;
  const bool controls = !m_controlsAge.isValid() || m_controlsAge.elapsed() >= 10000;
  const auto brightnessRevision = m_brightnessRevision;
  const auto webcamRevision = m_webcamRevision;
  const auto fnLockRevision = m_fnLockRevision;
  QPointer<SystemMonitor> self(this);
  m_client->requestMonitoringSnapshot(controls, [this, self, generation, controls, brightnessRevision, webcamRevision, fnLockRevision](const QVariantMap &snapshot) {
    if (!self) return;
    if (generation != m_monitorGeneration) return;
    m_metricsPending = false;
    if (!m_monitoringActive || snapshot.isEmpty()) return;
    if (controls) m_controlsAge.restart();
    applyMonitoringSnapshot(
      snapshot,
      !m_brightnessPending && brightnessRevision == m_brightnessRevision,
      !m_webcamPending && webcamRevision == m_webcamRevision,
      !m_fnLockPending && fnLockRevision == m_fnLockRevision);
  }, this);
}

void SystemMonitor::resetMetrics()
{
  bool anyChanged = false;
  const auto setText = [this, &anyChanged](QString &field, const QString &value, auto changed) {
    if (field != value) { field = value; anyChanged = true; (this->*changed)(); }
  };
  const auto setInt = [this, &anyChanged](int &field, int value, auto changed) {
    if (field != value) { field = value; anyChanged = true; (this->*changed)(); }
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
    anyChanged = true;
    emit cpuLimitsChanged();
  }
  if (m_dGpuCtgpW != -1 || m_dGpuDynamicBoostW != -1) {
    m_dGpuCtgpW = -1;
    m_dGpuDynamicBoostW = -1;
    anyChanged = true;
    emit dGpuLimitsChanged();
  }
  setText(m_waterCoolerFanSpeed, dash, &SystemMonitor::waterCoolerFanSpeedChanged);
  setText(m_waterCoolerPumpLevel, dash, &SystemMonitor::waterCoolerPumpLevelChanged);
  setInt(m_displayBrightness, -1, &SystemMonitor::displayBrightnessChanged);
  m_controlsAge.invalidate();
  m_queuedBrightness = -1;
  m_queuedWebcamEnabled.reset();
  m_queuedFnLock.reset();
  if (anyChanged)
    emit metricsUpdated();
}

void SystemMonitor::applyMonitoringSnapshot( const QVariantMap &snapshot,
                                             bool allowBrightnessUpdate,
                                             bool allowWebcamUpdate,
                                             bool allowFnLockUpdate )
{
  if ( snapshot.isEmpty() )
    return;

  const QString dash = QStringLiteral("--");
  const auto parseJsonObject = [](const QVariant &raw) {
    return QJsonDocument::fromJson(raw.toString().toUtf8()).object();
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
    const auto value = object.value(QLatin1String("pmscMode"));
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
  const auto formatted = [&dash](double value, const QString &unit, int precision = 0) {
    return (!std::isfinite(value) || value < 0) ? dash : QString::number(value, 'f', precision) + unit;
  };
  const auto setText = [this](QString &field, const QString &value, auto changed) {
    if (field != value) { field = value; (this->*changed)(); }
  };
  const auto setInt = [this](int &field, int value, auto changed) {
    if (field != value) { field = value; (this->*changed)(); }
  };

  const QString unitDegC = QStringLiteral("°C");
  const QString unitMHz = QStringLiteral(" MHz");
  const QString unitW = QStringLiteral(" W");
  const QString unitPct = QStringLiteral(" %");

  const auto cpuFanIt = snapshot.constFind(QStringLiteral("GetFanDataCPU"));
  const auto gpuFan1It = snapshot.constFind(QStringLiteral("GetFanDataGPU1"));
  const auto gpuFan2It = snapshot.constFind(QStringLiteral("GetFanDataGPU2"));
  const bool hasCpuFan = cpuFanIt != snapshot.constEnd();
  const bool hasGpuFan1 = gpuFan1It != snapshot.constEnd();
  const bool hasGpuFan2 = gpuFan2It != snapshot.constEnd();

  const QVariantMap cpuFanMap = hasCpuFan ? decodeMap(cpuFanIt.value()) : QVariantMap{};
  const QVariantMap gpuFan1Map = hasGpuFan1 ? decodeMap(gpuFan1It.value()) : QVariantMap{};
  const QVariantMap gpuFan2Map = hasGpuFan2 ? decodeMap(gpuFan2It.value()) : QVariantMap{};

  const QString keySpeed = QStringLiteral("speed");
  const QString keyRealRpm = QStringLiteral("realRpm");
  const QString keyTemp = QStringLiteral("temp");

  const int gpu1 = hasGpuFan1 ? fanMapValue(gpuFan1Map, keySpeed) : -1;
  const int gpu2 = hasGpuFan2 ? fanMapValue(gpuFan2Map, keySpeed) : -1;
  const int gpuFan = gpu1 < 0 ? gpu2 : gpu2 < 0 ? gpu1 : (gpu1 + gpu2) / 2;
  const int cpuRpmVal = hasCpuFan ? fanMapValue(cpuFanMap, keyRealRpm) : -1;
  const int gpu1Rpm = hasGpuFan1 ? fanMapValue(gpuFan1Map, keyRealRpm) : -1;
  const int gpu2Rpm = hasGpuFan2 ? fanMapValue(gpuFan2Map, keyRealRpm) : -1;
  const int gpuRpmVal = gpu1Rpm < 0 ? gpu2Rpm : gpu2Rpm < 0 ? gpu1Rpm : (gpu1Rpm + gpu2Rpm) / 2;
  const int cpuTempVal = hasCpuFan ? fanMapValue(cpuFanMap, keyTemp) : -1;

  if (hasCpuFan && (cpuTempVal >= 0 || m_cpuTemp == dash))
    setText(m_cpuTemp, formatted(cpuTempVal, unitDegC), &SystemMonitor::cpuTempChanged);
  const auto variantIntOr = [](const QVariant &v, int defaultValue) {
    bool ok = false;
    const int val = v.toInt(&ok);
    return ok ? val : defaultValue;
  };
  if (const auto it = snapshot.constFind(QStringLiteral("GetCpuFrequencyMHz")); it != snapshot.constEnd())
    setText(m_cpuFrequency, formatted(variantIntOr(it.value(), -1), unitMHz), &SystemMonitor::cpuFrequencyChanged);

  if (const auto it = snapshot.constFind(QStringLiteral("GetCpuPowerValuesJSON")); it != snapshot.constEnd()) {
    const auto cpu = parseJsonObject(it.value());
    setText(m_cpuPower, formatted(numeric(cpu,"powerDraw"), unitW, 1), &SystemMonitor::cpuPowerChanged);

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

  if (const auto it = snapshot.constFind(QStringLiteral("GetDGpuInfoValuesJSON")); it != snapshot.constEnd()) {
    const auto gpu = parseJsonObject(it.value());
    constexpr int kClockOffsetUnavailable = std::numeric_limits<int>::min();
    const auto parseClockOffset = [&](const char *key) -> int {
      const int val = optionalJsonInt(gpu, key, kClockOffsetUnavailable);
      return val == -999 ? kClockOffsetUnavailable : val;
    };
    setText(m_gpuTemp, formatted(numeric(gpu,"temp"), unitDegC), &SystemMonitor::gpuTempChanged);
    setText(m_gpuFrequency, formatted(fallback(numeric(gpu,"coreFrequency"),numeric(gpu,"coreFreq")), unitMHz), &SystemMonitor::gpuFrequencyChanged);
    setText(m_gpuPower, formatted(numeric(gpu,"powerDraw"), unitW, 1), &SystemMonitor::gpuPowerChanged);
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

  if (const auto it = snapshot.constFind(QStringLiteral("GetIGpuInfoValuesJSON")); it != snapshot.constEnd()) {
    const auto igpu = parseJsonObject(it.value());
    setText(m_iGpuFrequency, formatted(numeric(igpu,"coreFrequency"), unitMHz), &SystemMonitor::iGpuFrequencyChanged);
    setText(m_iGpuPower, formatted(numeric(igpu,"powerDraw"), unitW, 1), &SystemMonitor::iGpuPowerChanged);
    setText(m_iGpuTemp, formatted(numeric(igpu,"temp"), unitDegC), &SystemMonitor::iGpuTempChanged);
  }

  const int cpuSpeedVal = hasCpuFan ? fanMapValue(cpuFanMap, keySpeed) : -1;
  if (hasCpuFan && (cpuSpeedVal >= 0 || m_fanSpeed == dash))
    setText(m_fanSpeed, formatted(cpuSpeedVal, unitPct), &SystemMonitor::fanSpeedChanged);
  if ((hasGpuFan1 || hasGpuFan2) && (gpuFan >= 0 || m_gpuFanSpeed == dash))
    setText(m_gpuFanSpeed, formatted(gpuFan, unitPct), &SystemMonitor::gpuFanSpeedChanged);
  if (hasCpuFan)
    setInt(m_cpuFanRpm, cpuRpmVal, &SystemMonitor::cpuFanRpmChanged);
  if (hasGpuFan1 || hasGpuFan2)
    setInt(m_gpuFanRpm, gpuRpmVal, &SystemMonitor::gpuFanRpmChanged);

  if (const auto it = snapshot.constFind(QStringLiteral("GetWaterCoolerFanSpeed")); it != snapshot.constEnd()) {
    const int wcSpeed = variantIntOr(it.value(), -1);
    setText(m_waterCoolerFanSpeed, formatted(wcSpeed, unitPct), &SystemMonitor::waterCoolerFanSpeedChanged);
  }
  if (const auto it = snapshot.constFind(QStringLiteral("GetWaterCoolerPumpLevel")); it != snapshot.constEnd()) {
    static const std::array<QString, 5> kPumpLevels = {
      QStringLiteral("High"), QStringLiteral("Max"), QStringLiteral("Low"),
      QStringLiteral("Med"), QStringLiteral("Off")
    };
    const int pump = variantIntOr(it.value(), -1);
    const QString &lvl = (pump >= 0 && pump < static_cast<int>(kPumpLevels.size()))
      ? kPumpLevels[static_cast<size_t>(pump)]
      : dash;
    setText(m_waterCoolerPumpLevel, lvl, &SystemMonitor::waterCoolerPumpLevelChanged);
  }
  if (allowBrightnessUpdate) {
    if (const auto it = snapshot.constFind(QStringLiteral("GetDisplayBrightness")); it != snapshot.constEnd())
      setInt(m_displayBrightness, it.value().toInt(), &SystemMonitor::displayBrightnessChanged);
  }
  if (allowWebcamUpdate) {
    if (const auto it = snapshot.constFind(QStringLiteral("GetWebcamSWStatus")); it != snapshot.constEnd()) {
      const bool value = it.value().toBool();
      if (value != m_webcamEnabled) { m_webcamEnabled = value; emit webcamEnabledChanged(); }
    }
  }
  if (allowFnLockUpdate) {
    if (const auto it = snapshot.constFind(QStringLiteral("GetFnLockStatus")); it != snapshot.constEnd()) {
      const bool value = it.value().toBool();
      if (value != m_fnLock) { m_fnLock = value; emit fnLockChanged(); }
    }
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
  const auto generation = m_controlWriteGen;
  QPointer<SystemMonitor> self(this);
  m_client->setDisplayBrightnessAsync(target, [this, self, target, generation](bool success) {
    if (!self || generation != m_controlWriteGen) return;
    m_brightnessPending = false;
    ++m_brightnessRevision;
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
  const auto generation = m_controlWriteGen;
  QPointer< SystemMonitor > self( this );
  m_client->setWebcamEnabledAsync( target, this, [this, self, target, generation]( bool ok, const QString & ) {
    if ( !self || generation != m_controlWriteGen )
      return;
    m_webcamPending = false;
    ++m_webcamRevision;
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
  const auto generation = m_controlWriteGen;
  QPointer< SystemMonitor > self( this );
  m_client->setFnLockAsync( target, this, [this, self, target, generation]( bool ok, const QString & ) {
    if ( !self || generation != m_controlWriteGen )
      return;
    m_fnLockPending = false;
    ++m_fnLockRevision;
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

      if ( const auto it = data.constFind( QStringLiteral( "GetChargingProfilesAvailable" ) ); it != data.constEnd() )
      {
        if ( const QJsonDocument doc = QJsonDocument::fromJson( it.value().toString().toUtf8() );
             doc.isArray() )
        {
          const QJsonArray arr = doc.array();
          QStringList profiles;
          profiles.reserve( arr.size() );
          for ( const auto &v : arr )
            profiles << v.toString();
          if ( m_chargingProfilesAvailable != profiles )
          {
            m_chargingProfilesAvailable = std::move( profiles );
            emit chargingProfilesAvailableChanged();
          }
        }
      }

      if ( const auto it = data.constFind( QStringLiteral( "GetCurrentChargingProfile" ) ); it != data.constEnd() )
      {
        if ( QString p = it.value().toString(); m_currentChargingProfile != p )
        {
          m_currentChargingProfile = std::move( p );
          emit currentChargingProfileChanged();
        }
      }

      if ( const auto it = data.constFind( QStringLiteral( "GetChargingPrioritiesAvailable" ) ); it != data.constEnd() )
      {
        if ( const QJsonDocument doc = QJsonDocument::fromJson( it.value().toString().toUtf8() );
             doc.isArray() )
        {
          const QJsonArray arr = doc.array();
          QStringList priorities;
          priorities.reserve( arr.size() );
          for ( const auto &v : arr )
            priorities << v.toString();
          if ( m_chargingPrioritiesAvailable != priorities )
          {
            m_chargingPrioritiesAvailable = std::move( priorities );
            emit chargingPrioritiesAvailableChanged();
          }
        }
      }

      if ( const auto it = data.constFind( QStringLiteral( "GetCurrentChargingPriority" ) ); it != data.constEnd() )
      {
        if ( QString p = it.value().toString(); m_currentChargingPriority != p )
        {
          m_currentChargingPriority = std::move( p );
          emit currentChargingPriorityChanged();
        }
      }

      bool thresholdsAvail = false;
      if ( const auto it = data.constFind( QStringLiteral( "GetChargeEndAvailableThresholds" ) ); it != data.constEnd() )
      {
        if ( const QJsonDocument doc = QJsonDocument::fromJson( it.value().toString().toUtf8() );
             doc.isArray() && !doc.array().isEmpty() )
          thresholdsAvail = true;
      }
      if ( m_chargeThresholdsAvailable != thresholdsAvail )
      {
        m_chargeThresholdsAvailable = thresholdsAvail;
        emit chargeThresholdsAvailableChanged();
      }

      if ( m_chargeThresholdsAvailable )
      {
        if ( const auto it = data.constFind( QStringLiteral( "GetChargeStartThreshold" ) ); it != data.constEnd() )
        {
          const int val = it.value().toInt();
          if ( m_chargeStartThreshold != val )
          {
            m_chargeStartThreshold = val;
            emit chargeStartThresholdChanged();
          }
        }

        if ( const auto it = data.constFind( QStringLiteral( "GetChargeEndThreshold" ) ); it != data.constEnd() )
        {
          const int val = it.value().toInt();
          if ( m_chargeEndThreshold != val )
          {
            m_chargeEndThreshold = val;
            emit chargeEndThresholdChanged();
          }
        }

        if ( const auto it = data.constFind( QStringLiteral( "GetChargeType" ) ); it != data.constEnd() )
        {
          if ( QString t = it.value().toString(); m_chargeType != t )
          {
            m_chargeType = std::move( t );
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
