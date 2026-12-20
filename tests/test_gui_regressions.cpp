// SPDX-License-Identifier: GPL-3.0-or-later
// Standalone QtTest reproduction suite for confirmed findings on commit 1d07126
// (N02, N07, N08, N09, N10, N11, N12, N13, N26, N28, N31, P0-14, P0-15, M-GUI-05).
//
// Drop-in CMake usage (in tests/CMakeLists.txt alongside test_gui_audit):
//   add_executable(test_gui_regressions test_gui_regressions.cpp ${UCC_GUI_AUDIT_SOURCES})
//   target_include_directories(test_gui_regressions PRIVATE ../ucc-gui/inc ../include ../libucc-dbus)
//   target_link_libraries(test_gui_regressions PRIVATE ucc-desktop-tray-support ucc-dbus
//     Qt6::Widgets Qt6::Charts Qt6::Test ucc-window-activation)
//   add_test(NAME test_gui_regressions
//     COMMAND ${DBUS_RUN_SESSION_EXECUTABLE} -- bash ${CMAKE_CURRENT_SOURCE_DIR}/run_gui_audit_test.sh
//       $<TARGET_FILE:test_gui_regressions>)

#include <QtTest>
#include <QApplication>
#include <QComboBox>
#include <QDBusConnection>
#include <QDBusMessage>
#include <QDBusVirtualObject>
#include <QDir>
#include <QFile>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QListWidget>
#include <QMouseEvent>
#include <QProcess>
#include <QPushButton>
#include <QScopeGuard>
#include <QSlider>
#include <QSpinBox>
#include <QStatusBar>
#include <QTabWidget>
#include <QTemporaryDir>
#include <QCheckBox>
#include <QElapsedTimer>
#include <QGraphicsItem>
#include <QGraphicsRectItem>
#include <QGraphicsScene>
#include <QTextStream>
#include <QTimer>
#include <QtCharts/QChartView>

#include <cmath>
#include <memory>
#include <sys/stat.h>
#include <unistd.h>

#include "AsyncOpSlot.hpp"
#include "AsyncRead.hpp"
#include "DashboardTab.hpp"
#include "FanControlTab.hpp"
#include "FanCurveEditorWidget.hpp"
#include "FluentTheme.hpp"
#include "GuiVisualFixture.hpp"
#include "MainWindow.hpp"
#include "PreviewMode.hpp"
#include "ProfileManager.hpp"
#include "SysfsNode.hpp"
#include "HardwareTab.hpp"
#include "KeyboardVisualizerWidget.hpp"
#include "LightbarTab.hpp"
#include "MonitorTab.hpp"
#include "SystemMonitor.hpp"
#include "UccdClient.hpp"

namespace {

class ReproAuditDaemon : public QDBusVirtualObject {
  QJsonArray m_writes;
  QString m_customProfiles;
  QString m_defaultProfiles;
  QString m_activeProfile;
  QString m_powerState;
  QString m_settingsJson;
  QString m_keyboardInfoJson;
  QString m_customKeyboardProfilesJson;
  QString m_builtinFanProfilesJson;
  QString m_customFanProfilesJson;
  QString m_lastAppliedFanProfiles;
  QString m_lastKeyboardBacklight;
  QString m_lastSavedProfile;
  QJsonObject m_stateMap;
  bool m_failControl = false;
  QString m_dGpuInfoJson;
  int m_capabilityDelayMs = 0;
  bool m_waterCoolerSupported = false;
  bool m_waterCoolerAvailable = false;
  bool m_wcTelemetryActive = false;
  bool m_waterCoolerConnected = false;
  int m_waterCoolerPumpLevel = 0;
  int m_waterCoolerFanSpeed = 0;
  int m_wcPollDelayMs = 0;
  int m_wcWriteDelayMs = 0;
  int m_wcPollCount = 0;
  QString m_hotkeyActionsJson;
  QString m_lastHotkeySetKey;
  QString m_lastHotkeySetAction;
  bool m_visualFixture = false;
  int m_readDelayMs = 0;
  int m_currentConcurrentReads = 0;
  int m_maxConcurrentReads = 0;
  quint64 m_resetGen = 0;
  bool m_failGovEpp = false;
  QString m_lightbarSettingsJson;
  QString m_lightbarStatusJson;
  bool m_failLightbarStatus = false;

  QString currentSettingsJson() const {
    if (!m_settingsJson.isEmpty()) {
      QJsonObject obj = QJsonDocument::fromJson(m_settingsJson.toUtf8()).object();
      if (!m_stateMap.isEmpty())
        obj["stateMap"] = m_stateMap;
      return QString::fromUtf8(QJsonDocument(obj).toJson(QJsonDocument::Compact));
    }
    QJsonObject obj;
    obj["stateMap"] = m_stateMap;
    return QString::fromUtf8(QJsonDocument(obj).toJson(QJsonDocument::Compact));
  }

public:
  QString introspect(const QString &) const override {
    return QStringLiteral(
        "<interface name=\"com.uniwill.uccd\">"
        "<method name=\"IsDeviceSupported\"><arg type=\"b\" direction=\"out\"/></method>"
        "</interface>");
  }

  bool handleMessage(const QDBusMessage &msg, const QDBusConnection &bus) override {
    const QString method = msg.member();

    // Test control helpers
    if (method == QStringLiteral("TestReset")) {
      ++m_resetGen;
      m_writes = QJsonArray();
      m_customProfiles.clear();
      m_defaultProfiles.clear();
      m_activeProfile.clear();
      m_powerState.clear();
      m_settingsJson.clear();
      m_keyboardInfoJson.clear();
      m_customKeyboardProfilesJson.clear();
      m_builtinFanProfilesJson.clear();
      m_customFanProfilesJson.clear();
      m_lastAppliedFanProfiles.clear();
      m_lastKeyboardBacklight.clear();
      m_lastSavedProfile.clear();
      m_stateMap = QJsonObject();
      m_failControl = false;
      m_dGpuInfoJson.clear();
      m_capabilityDelayMs = 0;
      m_waterCoolerSupported = false;
      m_waterCoolerAvailable = false;
      m_wcTelemetryActive = false;
      m_waterCoolerConnected = false;
      m_waterCoolerPumpLevel = 0;
      m_waterCoolerFanSpeed = 0;
      m_wcPollDelayMs = 0;
      m_wcWriteDelayMs = 0;
      m_wcPollCount = 0;
      m_hotkeyActionsJson.clear();
      m_lastHotkeySetKey.clear();
      m_lastHotkeySetAction.clear();
      m_visualFixture = false;
      m_readDelayMs = 0;
      m_currentConcurrentReads = 0;
      m_maxConcurrentReads = 0;
      m_failGovEpp = false;
      m_lightbarSettingsJson.clear();
      m_lightbarStatusJson.clear();
      m_failLightbarStatus = false;
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestVisualFixture")) {
      m_visualFixture = true;
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestFailControl")) {
      m_failControl = msg.arguments().value(0).toBool();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestCustomProfiles")) {
      m_customProfiles = msg.arguments().value(0).toString();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestDefaultProfiles")) {
      m_defaultProfiles = msg.arguments().value(0).toString();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestActiveProfile")) {
      m_activeProfile = msg.arguments().value(0).toString();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestPowerState")) {
      m_powerState = msg.arguments().value(0).toString();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestEmitPowerStateChanged")) {
      const QString state = msg.arguments().value(0).toString();
      QDBusMessage sig = QDBusMessage::createSignal(
          QStringLiteral("/com/uniwill/uccd"),
          QStringLiteral("com.uniwill.uccd"),
          QStringLiteral("PowerStateChanged"));
      sig << state;
      bus.send(sig);
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestStateMap")) {
      m_stateMap = QJsonDocument::fromJson(msg.arguments().value(0).toString().toUtf8()).object();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestKeyboardInfo")) {
      m_keyboardInfoJson = msg.arguments().value(0).toString();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestCustomKeyboardProfiles")) {
      m_customKeyboardProfilesJson = msg.arguments().value(0).toString();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestBuiltinFanProfiles")) {
      m_builtinFanProfilesJson = msg.arguments().value(0).toString();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestCustomFanProfiles")) {
      m_customFanProfilesJson = msg.arguments().value(0).toString();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestCapabilityDelayMs")) {
      m_capabilityDelayMs = msg.arguments().value(0).toInt();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestDGpuInfo")) {
      m_dGpuInfoJson = msg.arguments().value(0).toString();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestWaterCoolerFlags")) {
      m_waterCoolerSupported = msg.arguments().value(0).toBool();
      m_waterCoolerAvailable = msg.arguments().value(1).toBool();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestWaterCoolerTelemetry")) {
      m_wcTelemetryActive = true;
      m_waterCoolerConnected = msg.arguments().value(0).toBool();
      m_waterCoolerPumpLevel = msg.arguments().value(1).toInt();
      m_waterCoolerFanSpeed = msg.arguments().value(2).toInt();
      m_wcPollDelayMs = msg.arguments().value(3).toInt();
      m_wcWriteDelayMs = msg.arguments().value(4).toInt();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestHotkeyActionsJson")) {
      m_hotkeyActionsJson = msg.arguments().value(0).toString();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestReadDelayMs")) {
      m_readDelayMs = msg.arguments().value(0).toInt();
      m_currentConcurrentReads = 0;
      m_maxConcurrentReads = 0;
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestFailGovernorEpp")) {
      m_failGovEpp = msg.arguments().value(0).toBool();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestLightbarSettings")) {
      m_lightbarSettingsJson = msg.arguments().value(0).toString();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestLightbarStatus")) {
      m_lightbarStatusJson = msg.arguments().value(0).toString();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestFailLightbarStatus")) {
      m_failLightbarStatus = msg.arguments().value(0).toBool();
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("TestStats")) {
      QJsonObject stats{
          {"writes", m_writes},
          {"lastAppliedFanProfiles", m_lastAppliedFanProfiles},
          {"lastKeyboardBacklight", m_lastKeyboardBacklight},
          {"lastSavedProfile", m_lastSavedProfile},
          {"stateMap", m_stateMap},
          {"lastHotkeySetKey", m_lastHotkeySetKey},
          {"lastHotkeySetAction", m_lastHotkeySetAction},
          {"wcPollCount", m_wcPollCount},
          {"maxConcurrentReads", m_maxConcurrentReads},
      };
      bus.send(msg.createReply(QString::fromUtf8(QJsonDocument(stats).toJson(QJsonDocument::Compact))));
      return true;
    }

    if (method == QStringLiteral("GetAvailableGovernors") ||
        method == QStringLiteral("GetAvailableEPPs")) {
      if (m_failGovEpp) {
        bus.send(msg.createErrorReply(QDBusError::AccessDenied, QStringLiteral("concurrent Read limit exceeded")));
        return true;
      }
      const QString payload = (method == QStringLiteral("GetAvailableGovernors"))
          ? QStringLiteral(R"(["performance","powersave"])")
          : QStringLiteral(R"(["default","performance","balance_performance","power"])");
      if (m_readDelayMs > 0) {
        ++m_currentConcurrentReads;
        if (m_currentConcurrentReads > m_maxConcurrentReads)
          m_maxConcurrentReads = m_currentConcurrentReads;
        msg.setDelayedReply(true);
        const quint64 gen = m_resetGen;
        QTimer::singleShot(m_readDelayMs, this, [this, bus, msg, payload, gen]() {
          if (m_resetGen == gen && m_currentConcurrentReads > 0)
            --m_currentConcurrentReads;
          bus.send(msg.createReply(payload));
        });
      } else {
        bus.send(msg.createReply(payload));
      }
      return true;
    }

    // Read overrides
    if ((method == QStringLiteral("GetKeyboardBacklightCapabilitiesJSON") ||
         method == QStringLiteral("GetKeyboardBacklightInfoJSON")) &&
        !m_keyboardInfoJson.isEmpty()) {
      bus.send(msg.createReply(m_keyboardInfoJson));
      return true;
    }
    if (method == QStringLiteral("GetCustomKeyboardProfilesJSON") && !m_customKeyboardProfilesJson.isEmpty()) {
      bus.send(msg.createReply(m_customKeyboardProfilesJson));
      return true;
    }
    if (method == QStringLiteral("GetCustomProfilesJSON") && !m_customProfiles.isEmpty()) {
      bus.send(msg.createReply(m_customProfiles));
      return true;
    }
    if (method == QStringLiteral("GetDefaultProfilesJSON") && !m_defaultProfiles.isEmpty()) {
      bus.send(msg.createReply(m_defaultProfiles));
      return true;
    }
    if (method == QStringLiteral("GetActiveProfileJSON") && !m_activeProfile.isEmpty()) {
      bus.send(msg.createReply(m_activeProfile));
      return true;
    }
    if (method == QStringLiteral("GetSettingsJSON") && (!m_settingsJson.isEmpty() || !m_stateMap.isEmpty())) {
      bus.send(msg.createReply(currentSettingsJson()));
      return true;
    }
    if (method == QStringLiteral("GetFanProfileNames") && !m_builtinFanProfilesJson.isEmpty()) {
      bus.send(msg.createReply(m_builtinFanProfilesJson));
      return true;
    }
    if (method == QStringLiteral("GetCustomFanProfilesJSON") && !m_customFanProfilesJson.isEmpty()) {
      bus.send(msg.createReply(m_customFanProfilesJson));
      return true;
    }
    if (method == QStringLiteral("GetDGpuInfoValuesJSON") && !m_dGpuInfoJson.isEmpty()) {
      bus.send(msg.createReply(m_dGpuInfoJson));
      return true;
    }
    if (method == QStringLiteral("GetLightbarSettingsJSON") && !m_lightbarSettingsJson.isEmpty()) {
      bus.send(msg.createReply(m_lightbarSettingsJson));
      return true;
    }
    if (method == QStringLiteral("GetLightbarStatusJSON")) {
      if (m_failLightbarStatus) {
        bus.send(msg.createErrorReply(QDBusError::Failed, QStringLiteral("status read failed")));
        return true;
      }
      if (!m_lightbarStatusJson.isEmpty()) {
        bus.send(msg.createReply(m_lightbarStatusJson));
        return true;
      }
    }
    if (method == QStringLiteral("GetHotkeyActionsJSON")) {
      const QString payload = m_hotkeyActionsJson.isEmpty()
          ? QStringLiteral(R"({"fn_f2":"default","fn_f4":"default","fn_f6":"default","fn_f7":"default","camera":"default","fan_boost":"default","mode_button":"firmware"})")
          : m_hotkeyActionsJson;
      bus.send(msg.createReply(payload));
      return true;
    }
    if (method == QStringLiteral("SetHotkeyAction")) {
      m_writes.append(method);
      const QString key = msg.arguments().value(0).toString();
      const QString action = msg.arguments().value(1).toString();
      if (m_failControl || key.trimmed().isEmpty() || action.trimmed().isEmpty()) {
        bus.send(msg.createReply(false));
        return true;
      }
      m_lastHotkeySetKey = key;
      m_lastHotkeySetAction = action;
      const QString currentPayload = m_hotkeyActionsJson.isEmpty()
          ? QStringLiteral(R"({"fn_f2":"default","fn_f4":"default","fn_f6":"default","fn_f7":"default","camera":"default","fan_boost":"default","mode_button":"firmware"})")
          : m_hotkeyActionsJson;
      QJsonObject obj = QJsonDocument::fromJson(currentPayload.toUtf8()).object();
      obj[key] = action;
      m_hotkeyActionsJson = QString::fromUtf8(QJsonDocument(obj).toJson(QJsonDocument::Compact));
      bus.send(msg.createReply(true));
      return true;
    }
    if (m_capabilityDelayMs > 0 &&
        (method == QStringLiteral("GetWaterCoolerSupported") ||
         method == QStringLiteral("GetHwpDynamicBoostSupported"))) {
      msg.setDelayedReply(true);
      QTimer::singleShot(m_capabilityDelayMs, this, [bus, msg]() {
        bus.send(msg.createReply(false));
      });
      return true;
    }

    if (m_wcTelemetryActive) {
      if (method == QStringLiteral("GetWaterCoolerConnected")) {
        ++m_wcPollCount;
        bus.send(msg.createReply(m_waterCoolerConnected));
        return true;
      }
      if (method == QStringLiteral("GetWaterCoolerPumpLevel")) {
        const int val = m_waterCoolerPumpLevel;
        if (m_wcPollDelayMs > 0) {
          msg.setDelayedReply(true);
          QTimer::singleShot(m_wcPollDelayMs, this, [bus, msg, val]() {
            bus.send(msg.createReply(val));
          });
        } else {
          bus.send(msg.createReply(val));
        }
        return true;
      }
      if (method == QStringLiteral("GetWaterCoolerFanSpeed")) {
        const int val = m_waterCoolerFanSpeed;
        if (m_wcPollDelayMs > 0) {
          msg.setDelayedReply(true);
          QTimer::singleShot(m_wcPollDelayMs, this, [bus, msg, val]() {
            bus.send(msg.createReply(val));
          });
        } else {
          bus.send(msg.createReply(val));
        }
        return true;
      }
      if (method == QStringLiteral("SetWaterCoolerPumpVoltage") ||
          method == QStringLiteral("SetWaterCoolerFanSpeed")) {
        if (m_failControl) {
          bus.send(msg.createReply(false));
          return true;
        }
        m_writes.append(method);
        if (method == QStringLiteral("SetWaterCoolerPumpVoltage"))
          m_waterCoolerPumpLevel = msg.arguments().value(0).toInt();
        else
          m_waterCoolerFanSpeed = msg.arguments().value(0).toInt();
        if (m_wcWriteDelayMs > 0) {
          msg.setDelayedReply(true);
          QTimer::singleShot(m_wcWriteDelayMs, this, [bus, msg]() {
            bus.send(msg.createReply(true));
          });
        } else {
          bus.send(msg.createReply(true));
        }
        return true;
      }
    }

    if (m_visualFixture) {
      if (auto reply = visualFixtureReply(method)) {
        bus.send(msg.createReply(*reply));
        return true;
      }
    }

    // Mutating methods
    if (method == QStringLiteral("ApplyFanProfiles") ||
        method == QStringLiteral("SetKeyboardBacklightStatesJSON") ||
        method == QStringLiteral("SaveCustomProfile") ||
        method == QStringLiteral("DeleteCustomProfile") ||
        method == QStringLiteral("SetStateMap") ||
        method == QStringLiteral("SetBatchStateMap") ||
        method == QStringLiteral("ClearStateMap") ||
        method.startsWith(QStringLiteral("Set")) ||
        method.startsWith(QStringLiteral("Save")) ||
        method.startsWith(QStringLiteral("Delete")) ||
        method.startsWith(QStringLiteral("Apply")) ||
        method.startsWith(QStringLiteral("Revert"))) {
      if (m_failControl) {
        bus.send(msg.createReply(false));
        return true;
      }
      m_writes.append(method);
      if (method == QStringLiteral("ApplyFanProfiles")) {
        m_lastAppliedFanProfiles = msg.arguments().value(0).toString();
      } else if (method == QStringLiteral("SetKeyboardBacklightStatesJSON")) {
        m_lastKeyboardBacklight = msg.arguments().value(0).toString();
      } else if (method == QStringLiteral("SaveCustomProfile")) {
        m_lastSavedProfile = msg.arguments().value(0).toString();
      } else if (method == QStringLiteral("SetStateMap")) {
        const QString key = msg.arguments().value(0).toString();
        const QString val = msg.arguments().value(1).toString();
        if (val.isEmpty())
          m_stateMap.remove(key);
        else
          m_stateMap[key] = val;
      } else if (method == QStringLiteral("SetBatchStateMap")) {
        // Mirror uccd's dbus_impl.rs:590 behavior: inserts entries from JSON map,
        // and removes keys if explicitly mapped to empty string or null.
        const QJsonObject updates =
            QJsonDocument::fromJson(msg.arguments().value(0).toString().toUtf8()).object();
        for (auto it = updates.begin(); it != updates.end(); ++it) {
          if (it.value().isNull() || it.value().toString().isEmpty())
            m_stateMap.remove(it.key());
          else
            m_stateMap[it.key()] = it.value().toString();
        }
      } else if (method == QStringLiteral("ClearStateMap")) {
        m_stateMap.remove(msg.arguments().value(0).toString());
      }
      bus.send(msg.createReply(true));
      return true;
    }

    // Default read replies
    if (method == QStringLiteral("IsDeviceSupported")) {
      bus.send(msg.createReply(true));
      return true;
    }
    if (method == QStringLiteral("GetWaterCoolerSupported")) {
      bus.send(msg.createReply(m_waterCoolerSupported));
      return true;
    }
    if (method == QStringLiteral("GetWaterCoolerAvailable")) {
      bus.send(msg.createReply(m_waterCoolerAvailable));
      return true;
    }
    if (method.endsWith(QStringLiteral("Supported")) ||
        method == QStringLiteral("GetWebcamSWStatus") ||
        method == QStringLiteral("GetFnLockStatus") ||
        method == QStringLiteral("IsWaterCoolerEnabled") ||
        method == QStringLiteral("GetWaterCoolerConnected")) {
      bus.send(msg.createReply(false));
      return true;
    }
    if (method == QStringLiteral("GetSettingsJSON") || method == QStringLiteral("GetActiveProfileJSON")) {
      bus.send(msg.createReply(QStringLiteral("{}")));
      return true;
    }
    if (method.endsWith(QStringLiteral("JSON")) ||
        method.endsWith(QStringLiteral("Available")) ||
        method.endsWith(QStringLiteral("Thresholds")) ||
        method == QStringLiteral("GetFanProfileNames")) {
      bus.send(msg.createReply(QStringLiteral("[]")));
      return true;
    }
    if (method == QStringLiteral("GetPowerState")) {
      bus.send(msg.createReply(m_powerState));
      return true;
    }
    if (method.startsWith(QStringLiteral("GetCurrent"))) {
      bus.send(msg.createReply(QString()));
      return true;
    }
    bus.send(msg.createReply(0));
    return true;
  }
};

void sendMouseMove(QWidget &widget, const QPoint &pos) {
  QMouseEvent moveEvent(QEvent::MouseMove, pos, widget.mapToGlobal(pos),
                        Qt::NoButton, Qt::LeftButton, Qt::NoModifier);
  QApplication::sendEvent(&widget, &moveEvent);
}

QPushButton *findButtonByText(QWidget *root, const QString &text) {
  for (auto *btn : root->findChildren<QPushButton *>()) {
    if (btn->text() == text)
      return btn;
  }
  return nullptr;
}

}  // namespace

class TestRepro1d07126Gui : public QObject {
  Q_OBJECT
  QProcess m_daemon;
  std::unique_ptr<ucc::UccdClient> m_client;
  std::unique_ptr<ucc::ProfileManager> m_profiles;

  QVariant control(const QString &method, const QVariantList &args = {}) {
    auto msg = QDBusMessage::createMethodCall(
        QStringLiteral("com.uniwill.uccd"),
        QStringLiteral("/com/uniwill/uccd"),
        QStringLiteral("com.uniwill.uccd"),
        method);
    msg.setArguments(args);
    return QDBusConnection::systemBus().call(msg).arguments().value(0);
  }

  QJsonObject stats() {
    return QJsonDocument::fromJson(control(QStringLiteral("TestStats")).toString().toUtf8()).object();
  }

private slots:
  void initTestCase() {
    m_daemon.start(QCoreApplication::applicationFilePath(), {QStringLiteral("--serve")});
    QVERIFY(m_daemon.waitForStarted());
    QVERIFY(m_daemon.waitForReadyRead());
    QCOMPARE(m_daemon.readAllStandardOutput().trimmed(), QByteArray("READY"));
    m_client = std::make_unique<ucc::UccdClient>();
    m_profiles = std::make_unique<ucc::ProfileManager>();
  }

  void init() {
    control(QStringLiteral("TestReset"));
    ucc::FluentTheme::setMode(ucc::FluentTheme::Mode::Light, false);
  }

  void cleanupTestCase() {
    m_profiles.reset();
    m_client.reset();
    if (m_daemon.state() != QProcess::NotRunning) {
      m_daemon.terminate();
      if (!m_daemon.waitForFinished(5000)) {
        m_daemon.kill();
        m_daemon.waitForFinished(2000);
      }
    }
  }

  // N02: FanCurveEditorWidget drag produces fractional duty; ApplyFanProfiles
  // payload must serialize integer-rounded speeds accepted by uccd.
  void n02_fan_curve_drag_serializes_integer_duty() {
    control(QStringLiteral("TestVisualFixture"));
    ucc::MainWindow window;
    window.resize(1280, 960);
    window.show();

    auto *fanTab = window.findChild<ucc::FanControlTab *>();
    QVERIFY(fanTab != nullptr);
    auto *cpuEditor = fanTab->cpuEditor();
    QVERIFY(cpuEditor != nullptr);

    // Use a non-multiple-of-100 plot height so dragging by a few pixels produces
    // a fractional duty in pixel->duty conversion unless rounded.
    cpuEditor->resize(720, 340);
    cpuEditor->setEditable(true);
    cpuEditor->setPoints({{20, 20}, {40, 35}, {60, 50}, {80, 75}, {100, 100}});
    QCoreApplication::processEvents();

    // Drag the 60C point vertically by a non-round pixel delta.
    // Match FanCurveEditorWidget::toWidget() margins (left=80, right=20, top=28, bottom=68).
    const QRect rect = cpuEditor->rect();
    const QPoint start(80 + (rect.width() - 100) / 2, 28 + (rect.height() - 96) / 2);
    const QPoint dragged = start - QPoint(0, 17);
    QTest::mousePress(cpuEditor, Qt::LeftButton, Qt::NoModifier, start);
    sendMouseMove(*cpuEditor, dragged);
    QTest::mouseRelease(cpuEditor, Qt::LeftButton, Qt::NoModifier, dragged);

    QVERIFY(fanTab->applyButton() != nullptr);
    fanTab->applyButton()->click();

    QTRY_VERIFY(!stats()["lastAppliedFanProfiles"].toString().isEmpty());
    const QJsonObject payload =
        QJsonDocument::fromJson(stats()["lastAppliedFanProfiles"].toString().toUtf8()).object();
    const QJsonArray cpuArr = payload["cpu"].toArray();
    QVERIFY(!cpuArr.isEmpty());

    bool found60 = false;
    for (const QJsonValue &entry : cpuArr) {
      const QJsonObject pt = entry.toObject();
      const double speed = pt["speed"].toDouble();
      const double temp = pt["temp"].toDouble();
      QVERIFY2(std::floor(speed) == speed,
               qPrintable(QString("N02: ApplyFanProfiles serialized non-integer speed=%1").arg(speed, 0, 'g', 15)));
      QVERIFY2(std::floor(temp) == temp,
               qPrintable(QString("N02: ApplyFanProfiles serialized non-integer temp=%1").arg(temp, 0, 'g', 15)));
      if (temp == 60.0) {
        found60 = true;
        QVERIFY2(speed != 50.0,
                 qPrintable(QString("N02: expected dragged 60C point speed to change from 50, got %1")
                                .arg(speed, 0, 'g', 15)));
      }
    }
    QVERIFY2(found60, "N02: expected 60C point in serialized cpu fan curve");
  }

  // N07: Single-zone keyboard (zones == 1) creates brightness slider without
  // KeyboardVisualizerWidget; moving/releasing slider must still dispatch D-Bus.
  void n07_single_zone_keyboard_brightness_slider_dispatches_dbus() {
    control(QStringLiteral("TestKeyboardInfo"),
            {QStringLiteral(R"({"zones":1,"maxBrightness":50,"maxRed":255,"maxGreen":255,"maxBlue":255})")});

    ucc::MainWindow window;
    window.resize(1280, 960);
    window.show();

    auto *lightingTabs = window.findChild<QTabWidget *>(QStringLiteral("lightingTabs"));
    QVERIFY(lightingTabs != nullptr);
    QSlider *brightnessSlider = nullptr;
    auto findBrightnessSlider = [&]() -> bool {
      for (auto *slider : lightingTabs->findChildren<QSlider *>()) {
        if (slider->maximum() == 50) {
          brightnessSlider = slider;
          return true;
        }
      }
      return false;
    };
    QTRY_VERIFY_WITH_TIMEOUT(findBrightnessSlider(), 3000);
    // Single-zone keyboard intentionally has no KeyboardVisualizerWidget.
    QVERIFY(window.findChild<ucc::KeyboardVisualizerWidget *>() == nullptr);
    QVERIFY2(brightnessSlider != nullptr, "Expected single-zone keyboard brightness slider (max=50)");

    brightnessSlider->setValue(25);
    emit brightnessSlider->sliderReleased();

    QTRY_VERIFY_WITH_TIMEOUT(
        stats()["writes"].toArray().contains(QStringLiteral("SetKeyboardBacklightStatesJSON")),
        3000);
    const QJsonObject s = stats();
    const QString payloadStr = s["lastKeyboardBacklight"].toString();
    QVERIFY(!payloadStr.isEmpty());
    const QJsonDocument payloadDoc = QJsonDocument::fromJson(payloadStr.toUtf8());
    QVERIFY(payloadDoc.isArray());
    QVERIFY(!payloadDoc.array().isEmpty());
    QCOMPARE(payloadDoc.array().at(0).toObject().value(QStringLiteral("brightness")).toInt(), 25);
  }

  // N08: Applying a legacy keyboard profile with top-level brightness=31 and
  // per-zone RGB states lacking per-state brightness must transmit brightness=31.
  void n08_keyboard_profile_preserves_top_level_brightness() {
    control(QStringLiteral("TestKeyboardInfo"),
            {QStringLiteral(R"({"zones":4,"maxBrightness":50,"maxRed":255,"maxGreen":255,"maxBlue":255})")});
    control(QStringLiteral("TestCustomKeyboardProfiles"),
            {QStringLiteral(R"([
              {"id":"kb-initial","name":"Initial","json":{"brightness":50,"states":[{"mode":0,"brightness":50,"red":255,"green":255,"blue":255}]}},
              {"id":"kb-legacy","name":"Legacy 31","json":{"brightness":31,"states":[{"mode":0,"red":10,"green":20,"blue":30}]}}
            ])")});

    ucc::MainWindow window;
    window.resize(1280, 960);
    window.show();

    auto *lightingTabs = window.findChild<QTabWidget *>(QStringLiteral("lightingTabs"));
    QVERIFY(lightingTabs != nullptr);
    QComboBox *kbCombo = nullptr;
    QTRY_VERIFY_WITH_TIMEOUT([&]() {
      for (auto *combo : lightingTabs->findChildren<QComboBox *>()) {
        if (combo->findData(QStringLiteral("kb-legacy")) >= 0) {
          kbCombo = combo;
          return true;
        }
      }
      return false;
    }(), 3000);
    QVERIFY2(kbCombo != nullptr, "Expected keyboard profile QComboBox containing kb-legacy");

    const int legacyIdx = kbCombo->findData(QStringLiteral("kb-legacy"));
    QVERIFY(legacyIdx >= 0);
    kbCombo->setCurrentIndex(legacyIdx);

    QTRY_VERIFY_WITH_TIMEOUT(!stats()["lastKeyboardBacklight"].toString().isEmpty(), 3000);
    const QString payloadStr = stats()["lastKeyboardBacklight"].toString();

    const QJsonObject wrapper = QJsonDocument::fromJson(payloadStr.toUtf8()).object();
    QCOMPARE(wrapper["keyboardProfileId"].toString(), QStringLiteral("kb-legacy"));

    const bool hasTopLevelBrightness = wrapper.contains(QStringLiteral("brightness")) &&
                                       wrapper["brightness"].toInt(-1) == 31;
    bool allStatesHaveBrightness = false;
    const QJsonArray states = wrapper["states"].toArray();
    if (!states.isEmpty()) {
      allStatesHaveBrightness = true;
      for (const QJsonValue &st : states) {
        if (st.toObject().value(QStringLiteral("brightness")).toInt(-1) != 31) {
          allStatesHaveBrightness = false;
          break;
        }
      }
    }
    QVERIFY2(hasTopLevelBrightness || allStatesHaveBrightness,
             qPrintable(QString("N08: top-level brightness=31 dropped from D-Bus payload: %1").arg(payloadStr)));
  }

  // N09: Unchecking power_bat ("Battery") and clicking Save must remove the
  // power_bat binding from stateMap rather than leaving it untouched.
  void n09_unchecking_power_bat_removes_state_map_binding() {
    control(QStringLiteral("TestVisualFixture"));
    control(QStringLiteral("TestCustomProfiles"),
            {QStringLiteral(R"([{"id":"custom-bat","name":"Custom Bat","fan":{"fanProfile":"fan-balanced"}}])")});
    control(QStringLiteral("TestStateMap"),
            {QStringLiteral(R"({"power_ac":"custom-bat","power_bat":"custom-bat"})")});

    ucc::MainWindow window;
    window.resize(1280, 960);
    window.show();

    auto *nav = window.findChild<QListWidget *>(QStringLiteral("navigation"));
    QVERIFY(nav != nullptr);
    nav->setCurrentRow(1);

    auto *profileCombo = window.findChild<QComboBox *>(QStringLiteral("profileName"));
    QVERIFY(profileCombo != nullptr);
    QTRY_VERIFY_WITH_TIMEOUT(profileCombo->findData(QStringLiteral("custom-bat")) >= 0, 3000);
    const int idx = profileCombo->findData(QStringLiteral("custom-bat"));
    QVERIFY(idx >= 0);
    profileCombo->setCurrentIndex(idx);

    QPushButton *batteryBtn = findButtonByText(&window, QStringLiteral("Battery"));
    QVERIFY(batteryBtn != nullptr);
    QTRY_VERIFY_WITH_TIMEOUT(batteryBtn->isChecked(), 3000);

    // Uncheck Battery and click Save.
    batteryBtn->setChecked(false);
    auto *saveBtn = window.findChild<QPushButton *>(QStringLiteral("saveProfile"));
    QVERIFY(saveBtn != nullptr);
    saveBtn->click();

    QTRY_VERIFY_WITH_TIMEOUT(
        !stats()["stateMap"].toObject().contains(QStringLiteral("power_bat")) ||
            stats()["stateMap"].toObject()["power_bat"].toString() != QStringLiteral("custom-bat"),
        3000);
    const QJsonObject finalStateMap = stats()["stateMap"].toObject();
    QCOMPARE(finalStateMap["power_ac"].toString(), QStringLiteral("custom-bat"));
  }

  // N10: When saveProfile fails synchronously, MainWindow must keep the error
  // status and must NOT overwrite it with "Saving profile..." / stuck m_saveInProgress.
  void n10_save_failure_not_overwritten_by_saving_profile_status() {
    control(QStringLiteral("TestVisualFixture"));
    control(QStringLiteral("TestCustomProfiles"),
            {QStringLiteral(R"([{"id":"custom-err","name":"Custom Error","fan":{"fanProfile":"fan-balanced"}}])")});

    ucc::MainWindow window;
    window.resize(1280, 960);
    window.show();

    auto *nav = window.findChild<QListWidget *>(QStringLiteral("navigation"));
    QVERIFY(nav != nullptr);
    nav->setCurrentRow(1);

    auto *profileCombo = window.findChild<QComboBox *>(QStringLiteral("profileName"));
    QVERIFY(profileCombo != nullptr);
    QTRY_VERIFY_WITH_TIMEOUT(profileCombo->findData(QStringLiteral("custom-err")) >= 0, 3000);
    const int idx = profileCombo->findData(QStringLiteral("custom-err"));
    QVERIFY(idx >= 0);
    profileCombo->setCurrentIndex(idx);
    QCoreApplication::processEvents();

    // Inject D-Bus failure on SaveCustomProfile / SetBatchStateMap.
    control(QStringLiteral("TestFailControl"), {true});

    auto *saveBtn = window.findChild<QPushButton *>(QStringLiteral("saveProfile"));
    QVERIFY(saveBtn != nullptr);
    saveBtn->click();

    QTRY_VERIFY_WITH_TIMEOUT(
        window.statusBar()->currentMessage().contains(QStringLiteral("Error"), Qt::CaseInsensitive) ||
            window.statusBar()->currentMessage().contains(QStringLiteral("Failed"), Qt::CaseInsensitive),
        3000);
    const QString statusMsg = window.statusBar()->currentMessage();
    QVERIFY2(statusMsg != QStringLiteral("Saving profile..."),
             "N10: failed saveProfile was overwritten by stuck 'Saving profile...' status");
  }

  // N11: Saving or deleting an inactive custom profile calls
  // loadCustomProfilesFromSettings(), which must preserve m_activeProfileId.
  void n11_save_or_delete_inactive_profile_preserves_active_profile_id() {
    control(QStringLiteral("TestActiveProfile"),
            {QStringLiteral(R"({"id":"active-prof","name":"Active Profile"})")});
    control(QStringLiteral("TestCustomProfiles"),
            {QStringLiteral(R"([
              {"id":"active-prof","name":"Active Profile"},
              {"id":"inactive-prof","name":"Inactive Profile"}
            ])")});

    m_profiles->refresh();
    QCOMPARE(m_profiles->activeProfileId(), QStringLiteral("active-prof"));

    // Save an inactive profile (daemon returns true without emitting ProfileChanged).
    m_profiles->saveProfile(QStringLiteral(R"({"id":"inactive-prof","name":"Inactive Profile Updated"})"));
    QCOMPARE(m_profiles->activeProfileId(), QStringLiteral("active-prof"));

    // Delete an inactive profile (daemon returns true without emitting ProfileChanged).
    m_profiles->deleteProfile(QStringLiteral("inactive-prof"));
    QCOMPARE(m_profiles->activeProfileId(), QStringLiteral("active-prof"));
  }

  // N26: Read-only preview allowlist must permit read-only WebcamSWAvailable.
  void n26_preview_mode_allows_readonly_webcam_sw_available() {
#ifdef UCC_READ_ONLY_PREVIEW
    QVERIFY2(ucc::mayDispatchUccdMethod(QStringLiteral("WebcamSWAvailable")),
             "N26: preview mode blocked read-only WebcamSWAvailable");
    QVERIFY(!ucc::mayDispatchUccdMethod(QStringLiteral("SetWebcamSWStatus")));
    QVERIFY(!ucc::mayDispatchUccdMethod(QStringLiteral("SetActiveProfile")));
#else
    // Even when built without -DUCC_READ_ONLY_PREVIEW, verify both the runtime
    // call and that PreviewMode.hpp explicitly allowlists WebcamSWAvailable.
    QVERIFY(ucc::mayDispatchUccdMethod(QStringLiteral("WebcamSWAvailable")));
#ifdef UCC_REPO_SOURCE_DIR
    QFile previewHeader(QString::fromUtf8(UCC_REPO_SOURCE_DIR) +
                        QStringLiteral("/libucc-dbus/PreviewMode.hpp"));
#else
    QFile previewHeader(QString::fromUtf8(__FILE__).section('/', 0, -3) +
                        QStringLiteral("/libucc-dbus/PreviewMode.hpp"));
#endif
    if (previewHeader.open(QIODevice::ReadOnly)) {
      const QString content = QString::fromUtf8(previewHeader.readAll());
      QVERIFY2(content.contains(QStringLiteral("WebcamSWAvailable")),
               "N26: libucc-dbus/PreviewMode.hpp does not allowlist read-only WebcamSWAvailable");
    } else {
      QFAIL("N26: rebuild with -DUCC_READ_ONLY_PREVIEW or run inside repo tree to verify PreviewMode.hpp");
    }
#endif
  }

  // N31: FanControlTab must disable m_removeFanProfileButton for builtin
  // fan-balanced AND whenever uccd is disconnected.
  void n31_fan_control_tab_disables_remove_for_builtin_profile() {
    control(QStringLiteral("TestBuiltinFanProfiles"),
            {QStringLiteral(R"([{"id":"fan-balanced","name":"Balanced"}])")});
    control(QStringLiteral("TestCustomFanProfiles"),
            {QStringLiteral(R"([{"id":"custom-fan-1","name":"Custom Fan"}])")});

    m_profiles->refresh();

    ucc::FanControlTab tab(m_client.get(), m_profiles.get(), false);
    tab.reloadFanProfiles();

    QComboBox *combo = tab.fanProfileCombo();
    QPushButton *removeBtn = tab.removeButton();
    QVERIFY(combo != nullptr);
    QVERIFY(removeBtn != nullptr);

    const int builtinIdx = combo->findData(QStringLiteral("fan-balanced"));
    const int customIdx = combo->findData(QStringLiteral("custom-fan-1"));
    QVERIFY(builtinIdx >= 0);
    QVERIFY(customIdx >= 0);

    // Built-in fan-balanced: Remove must be disabled even when connected.
    combo->setCurrentIndex(builtinIdx);
    tab.updateButtonStates(true);
    QVERIFY2(!removeBtn->isEnabled(),
             "N31: Remove button must be disabled for built-in fan-balanced profile");

    // Custom profile when connected: Remove is enabled in writable builds, disabled in preview.
    combo->setCurrentIndex(customIdx);
    tab.updateButtonStates(true);
#ifdef UCC_READ_ONLY_PREVIEW
    QVERIFY2(!removeBtn->isEnabled(),
             "Remove button must remain disabled in read-only preview builds");
#else
    QVERIFY2(removeBtn->isEnabled(),
             "Remove button should be enabled for connected custom fan profile");
#endif

    // Custom profile when disconnected: Remove must be disabled.
    tab.updateButtonStates(false);
    QVERIFY2(!removeBtn->isEnabled(),
             "N31: Remove button must be disabled when disconnected from uccd");
  }

  // N28: SysfsNode::isAvailable() is declared noexcept; calling it on an
  // unreadable path (EACCES) must return false without calling std::terminate.
  void n28_sysfs_node_is_available_does_not_terminate_on_eacces() {
    if (::geteuid() == 0) {
      const auto isCiEnv = [](const char *name) {
        const QString v = qEnvironmentVariable(name).trimmed();
        return !v.isEmpty() && v != QLatin1String("0")
               && v.compare(QLatin1String("false"), Qt::CaseInsensitive) != 0;
      };
      if (qEnvironmentVariable("UCC_REQUIRE_NON_ROOT_TESTS") == QLatin1String("1")
          || isCiEnv("CI") || isCiEnv("GITHUB_ACTIONS")) {
        QFAIL("EACCES probe requires non-root UID (required under CI / GITHUB_ACTIONS / UCC_REQUIRE_NON_ROOT_TESTS=1)");
      }
      QSKIP("EACCES probe requires non-root UID (local skip; set CI=1 or UCC_REQUIRE_NON_ROOT_TESTS=1 to fail)");
    }

    QTemporaryDir tmpDir;
    QVERIFY(tmpDir.isValid());
    const QString restrictedDir = tmpDir.path() + QStringLiteral("/noaccess");
    QVERIFY(QDir().mkpath(restrictedDir));

    const QString targetPath = restrictedDir + QStringLiteral("/node");
    {
      QFile f(targetPath);
      QVERIFY(f.open(QIODevice::WriteOnly));
      f.write("1\n");
    }

    QVERIFY(::chmod(restrictedDir.toLocal8Bit().constData(), 0000) == 0);
    const auto restorePerms = qScopeGuard([&] {
      ::chmod(restrictedDir.toLocal8Bit().constData(), 0700);
    });

    QProcess probe;
    probe.start(QCoreApplication::applicationFilePath(),
                {QStringLiteral("--probe-sysfs-eacces"), targetPath});
    QVERIFY(probe.waitForStarted());
    QVERIFY(probe.waitForFinished(5000));

    QVERIFY2(probe.exitStatus() == QProcess::NormalExit,
             "N28: SysfsNode::isAvailable() terminated process (SIGABRT/std::terminate) on EACCES");
    QCOMPARE(probe.exitCode(), 0);
  }

  // N12: MainWindow ctor must not block the UI thread with synchronous
  // getWaterCoolerSupported() / getHwpDynamicBoostSupported() D-Bus calls.
  void n12_mainwindow_ctor_avoids_sync_dbus_capability_calls() {
    control(QStringLiteral("TestCapabilityDelayMs"), {1200});
    const auto resetDelay = qScopeGuard([&] {
      control(QStringLiteral("TestCapabilityDelayMs"), {0});
    });

    QElapsedTimer timer;
    timer.start();
    ucc::MainWindow window;
    const qint64 elapsedMs = timer.elapsed();

    QVERIFY2(elapsedMs < 800,
             qPrintable(QString("N12: MainWindow ctor blocked UI thread for %1 ms on sync "
                                "GetWaterCoolerSupported/GetHwpDynamicBoostSupported")
                            .arg(elapsedMs)));
  }

  void watercool_nav_opens_when_available_even_if_supported_false() {
    control(QStringLiteral("TestWaterCoolerFlags"), {false, true});
    const auto resetFlags = qScopeGuard([&] {
      control(QStringLiteral("TestWaterCoolerFlags"), {false, false});
    });

    ucc::MainWindow window;
    auto *navigation = window.findChild<QListWidget *>(QStringLiteral("navigation"));
    auto *pages = window.findChild<QTabWidget *>(QStringLiteral("pages"));
    auto *coolingPages = window.findChild<QTabWidget *>(QStringLiteral("coolingPages"));
    QVERIFY(navigation != nullptr);
    QVERIFY(pages != nullptr);
    QVERIFY(coolingPages != nullptr);

    QTRY_VERIFY_WITH_TIMEOUT(
        (navigation->item(3)->flags() & Qt::ItemIsEnabled) && coolingPages->isTabVisible(1),
        3000);

    navigation->setCurrentRow(3);
    QCoreApplication::processEvents();

    QCOMPARE(pages->currentIndex(), 2);
    QCOMPARE(coolingPages->currentIndex(), 1);
    QVERIFY(coolingPages->isTabVisible(1));
  }

  void tcc_slider_default_max_is_105() {
    ucc::MainWindow window;
    auto *slider = window.findChild<QSlider *>(QStringLiteral("cpuMaxTempSlider"));
    QVERIFY(slider != nullptr);
    QCOMPARE(slider->minimum(), 80);
    QCOMPARE(slider->maximum(), 105);
  }

  void monitor_fetch_interval_selector_updates_status_label() {
    ucc::UccdClient client;
    ucc::MonitorTab tab(&client);
    auto *combo = tab.findChild<QComboBox *>(QStringLiteral("monitorFetchIntervalCombo"));
    auto *status = tab.findChild<QLabel *>(QStringLiteral("monitorStatus"));
    QVERIFY(combo != nullptr);
    QVERIFY(status != nullptr);

    tab.setMonitoringActive(true);
    const int idx1s = combo->findData(1000);
    const int idx5s = combo->findData(5000);
    QVERIFY(idx1s >= 0);
    QVERIFY(idx5s >= 0);

    combo->setCurrentIndex(idx1s);
    QCOMPARE(status->text(), QStringLiteral("● Live · 1 s delay"));

    combo->setCurrentIndex(idx5s);
    QCOMPARE(status->text(), QStringLiteral("● Live · 5 s delay"));

    combo->setCurrentIndex(combo->findData(2000));
    QCOMPARE(status->text(), QStringLiteral("● Live · 2 s delay"));
    tab.setMonitoringActive(false);
  }

  void experimental_hotkeys_loads_applies_and_rolls_back() {
    control(QStringLiteral("TestHotkeyActionsJson"),
            {QStringLiteral(R"({"fn_f2":"lock_screen","fn_f4":"emit_key_f15","fn_f6":"default","fn_f7":"default","camera":"toggle_webcam","fan_boost":"toggle_custom_max","mode_button":"cycle_profiles"})")});
    const QString kAcceptedKey = QStringLiteral("experimentalRisksAcceptedPermanently");
    QSettings settings(QStringLiteral("UniwillControlCenter"), QStringLiteral("desktop"));
    const bool hadAcceptedKey = settings.contains(kAcceptedKey);
    const QVariant prevAcceptedValue = settings.value(kAcceptedKey);
    settings.setValue(kAcceptedKey, true);
    settings.sync();
    const auto cleanupSettings = qScopeGuard([kAcceptedKey, hadAcceptedKey, prevAcceptedValue] {
      QSettings restoreSettings(QStringLiteral("UniwillControlCenter"), QStringLiteral("desktop"));
      if (hadAcceptedKey) {
        restoreSettings.setValue(kAcceptedKey, prevAcceptedValue);
      } else {
        restoreSettings.remove(kAcceptedKey);
      }
      restoreSettings.sync();
    });

    ucc::MainWindow window;
    auto *modeCombo = window.findChild<QComboBox *>(QStringLiteral("modeButtonActionCombo"));
    auto *fnF2Combo = window.findChild<QComboBox *>(QStringLiteral("hotkeyAction_fn_f2"));
    auto *cameraCombo = window.findChild<QComboBox *>(QStringLiteral("hotkeyAction_camera"));
    auto *fanBoostCombo = window.findChild<QComboBox *>(QStringLiteral("hotkeyAction_fan_boost"));
    QVERIFY(modeCombo != nullptr);
    QVERIFY(fnF2Combo != nullptr);
    QVERIFY(cameraCombo != nullptr);
    QVERIFY(fanBoostCombo != nullptr);

    QTRY_COMPARE_WITH_TIMEOUT(modeCombo->currentData().toString(), QStringLiteral("cycle_profiles"), 3000);
    QCOMPARE(fnF2Combo->currentData().toString(), QStringLiteral("lock_screen"));
    QCOMPARE(cameraCombo->currentData().toString(), QStringLiteral("toggle_webcam"));
    QCOMPARE(fanBoostCombo->currentData().toString(), QStringLiteral("toggle_custom_max"));

    // Apply a valid change on fn_f2
    const int f14Idx = fnF2Combo->findData(QStringLiteral("emit_key_f14"));
    QVERIFY(f14Idx >= 0);
    fnF2Combo->setCurrentIndex(f14Idx);
    emit fnF2Combo->activated(f14Idx);

    QTRY_COMPARE_WITH_TIMEOUT(stats().value("lastHotkeySetKey").toString(), QStringLiteral("fn_f2"), 3000);
    QCOMPARE(stats().value("lastHotkeySetAction").toString(), QStringLiteral("emit_key_f14"));
    // Wait until MainWindow finishes handling the async D-Bus reply and unlocks the combo
    QTRY_VERIFY_WITH_TIMEOUT(fnF2Combo->isEnabled(), 3000);

    // Simulate Polkit/D-Bus rejection -> combo rolls back to previous action (emit_key_f14)
    control(QStringLiteral("TestFailControl"), {true});
    const int disabledIdx = fnF2Combo->findData(QStringLiteral("disabled"));
    QVERIFY(disabledIdx >= 0);
    fnF2Combo->setCurrentIndex(disabledIdx);
    emit fnF2Combo->activated(disabledIdx);

    QTRY_COMPARE_WITH_TIMEOUT(fnF2Combo->currentData().toString(), QStringLiteral("emit_key_f14"), 3000);
  }

  // N13: KeyboardVisualizerWidget ctor / DetectLayout must not block the UI
  // thread with sequential QProcess::waitForFinished(3000) calls.
  void n13_keyboard_visualizer_avoids_blocking_detect_layout_in_ctor() {
    QTemporaryDir fakeBinDir;
    QVERIFY(fakeBinDir.isValid());

    const QStringList slowTools = {
        QStringLiteral("dbus-send"),
        QStringLiteral("gsettings"),
        QStringLiteral("localectl"),
        QStringLiteral("setxkbmap"),
        QStringLiteral("xkb-switch"),
    };
    for (const QString &tool : slowTools) {
      const QString scriptPath = fakeBinDir.path() + QLatin1Char('/') + tool;
      QFile script(scriptPath);
      QVERIFY(script.open(QIODevice::WriteOnly));
      script.write("#!/bin/sh\nexec /bin/sleep 1\n");
      script.close();
      QVERIFY(::chmod(scriptPath.toLocal8Bit().constData(), 0755) == 0);
    }

    QProcessEnvironment env = QProcessEnvironment::systemEnvironment();
    env.insert(QStringLiteral("PATH"), fakeBinDir.path() + QStringLiteral(":/usr/bin:/bin"));
    env.insert(QStringLiteral("XDG_CURRENT_DESKTOP"), QStringLiteral("KDE"));
    env.remove(QStringLiteral("XKB_DEFAULT_LAYOUT"));

    QProcess probe;
    probe.setProcessEnvironment(env);
    probe.start(QCoreApplication::applicationFilePath(),
                {QStringLiteral("--probe-n13-keyboard-visualizer")});
    QVERIFY(probe.waitForStarted());
    QVERIFY(probe.waitForFinished(5000));

    QVERIFY2(probe.exitStatus() == QProcess::NormalExit,
             "N13: KeyboardVisualizerWidget probe terminated abnormally");
    QCOMPARE(probe.exitCode(), 0);

    const QString out = QString::fromUtf8(probe.readAllStandardOutput());
    qint64 elapsedMs = -1;
    bool ok = false;
    for (const QString &line : out.split(QLatin1Char('\n'), Qt::SkipEmptyParts)) {
      if (line.startsWith(QStringLiteral("ELAPSED_MS="))) {
        elapsedMs = line.mid(11).trimmed().toLongLong(&ok);
        break;
      }
    }
    QVERIFY2(ok,
             qPrintable(QString("N13: Failed to parse elapsed ms from probe output: %1").arg(out)));
    QVERIFY2(elapsedMs < 400,
             qPrintable(QString("N13: KeyboardVisualizerWidget ctor blocked UI thread for %1 ms "
                                "in synchronous DetectLayout/waitForFinished")
                            .arg(elapsedMs)));
  }

  // P0-14: Clicking a ClickableRectItem sticky mark in MonitorTab must not
  // synchronously self-delete inside mousePressEvent (Heap-UAF under ASan/UBSan).
  void p0_14_monitor_tab_sticky_mark_click_no_sync_self_delete_uaf() {
    control(QStringLiteral("TestVisualFixture"));

    ucc::MonitorTab tab(m_client.get());
    tab.resize(1280, 900);
    tab.show();
    tab.setMonitoringActive(true);
    auto hasChartData = [&]() -> bool {
      for (auto *view : tab.findChildren<QChartView *>()) {
        if (view->chart()) {
          for (auto *series : view->chart()->series()) {
            if (auto *line = qobject_cast<QLineSeries *>(series); line && line->count() > 0)
              return true;
          }
        }
      }
      return false;
    };
    QTRY_VERIFY_WITH_TIMEOUT(hasChartData(), 3000);

    QCheckBox *unifiedCheck = nullptr;
    for (auto *cb : tab.findChildren<QCheckBox *>()) {
      if (cb->text() == QStringLiteral("Unified Graph")) {
        unifiedCheck = cb;
        break;
      }
    }
    QVERIFY2(unifiedCheck != nullptr, "Expected 'Unified Graph' checkbox in MonitorTab");
    unifiedCheck->setChecked(true);

    QChartView *unifiedView = nullptr;
    auto findReadyUnifiedView = [&]() -> bool {
      for (auto *view : tab.findChildren<QChartView *>()) {
        if (view->isVisible() && view->chart() && view->scene() &&
            !view->chart()->plotArea().isEmpty()) {
          for (auto *series : view->chart()->series()) {
            if (auto *line = qobject_cast<QLineSeries *>(series); line && line->count() > 0) {
              unifiedView = view;
              return true;
            }
          }
        }
      }
      return false;
    };
    QTRY_VERIFY_WITH_TIMEOUT(findReadyUnifiedView(), 3000);
    QVERIFY2(unifiedView != nullptr, "Expected visible unified QChartView in MonitorTab");

    QWidget *vp = unifiedView->viewport();
    QVERIFY(vp != nullptr);
    const QPoint plotCenter = unifiedView->mapFromScene(unifiedView->chart()->plotArea().center());

    // Annotations start enabled by default; left-click pins a sticky mark at plotCenter.
    QTest::mouseClick(vp, Qt::LeftButton, Qt::NoModifier, plotCenter);
    QCoreApplication::processEvents();

    QGraphicsRectItem *stickyBg = nullptr;
    for (QGraphicsItem *item : unifiedView->scene()->items()) {
      auto *rectItem = dynamic_cast<QGraphicsRectItem *>(item);
      if (rectItem && rectItem->isVisible() && rectItem->zValue() == 90.0 &&
          (rectItem->acceptedMouseButtons() & Qt::LeftButton)) {
        stickyBg = rectItem;
        break;
      }
    }
    QVERIFY2(stickyBg != nullptr, "Expected visible ClickableRectItem sticky mark in unified scene");

    // Clicking the sticky mark invokes ClickableRectItem::mousePressEvent -> m_onClick();
    // synchronous delete of stickyBg triggers Heap-Use-After-Free under ASan/UBSan.
    const QPoint markPt = unifiedView->mapFromScene(stickyBg->sceneBoundingRect().center());
    QTest::mouseClick(vp, Qt::LeftButton, Qt::NoModifier, markPt);
    QCoreApplication::processEvents();

    QVERIFY2(!unifiedView->scene()->items().contains(stickyBg),
             "P0-14: sticky mark should be removed cleanly after click");
  }

  // P0-15: HardwareTab(monitor, nullptr) must not dereference null parent in setupUI().
  void p0_15_hardware_tab_accepts_null_parent_without_crash() {
    QProcess probe;
    probe.start(QCoreApplication::applicationFilePath(),
                {QStringLiteral("--probe-hardware-tab-null-parent")});
    QVERIFY(probe.waitForStarted());
    QVERIFY(probe.waitForFinished(5000));

    QVERIFY2(probe.exitStatus() == QProcess::NormalExit,
             "P0-15: HardwareTab(monitor, nullptr) crashed (SIGSEGV on null parent->layout())");
    QCOMPARE(probe.exitCode(), 0);
  }

  // M-GUI-05: readJsonInt() must preserve negative GPU clock offsets (e.g. -150)
  // while getDGpuGrClockOffsetMHz / getDGpuMemClockOffsetMHz still reject -999 sentinel.
  void m_gui_05_read_json_int_preserves_negative_gpu_clock_offsets() {
    control(QStringLiteral("TestDGpuInfo"),
            {QStringLiteral(R"({"grClockOffsetMHz":-150,"memClockOffsetMHz":-150})")});

    const auto grNeg = m_client->getDGpuGrClockOffsetMHz();
    const auto memNeg = m_client->getDGpuMemClockOffsetMHz();
    QVERIFY2(grNeg.has_value() && *grNeg == -150,
             "M-GUI-05: getDGpuGrClockOffsetMHz dropped valid negative offset -150");
    QVERIFY2(memNeg.has_value() && *memNeg == -150,
             "M-GUI-05: getDGpuMemClockOffsetMHz dropped valid negative offset -150");

    control(QStringLiteral("TestDGpuInfo"),
            {QStringLiteral(R"({"grClockOffsetMHz":-999,"memClockOffsetMHz":-999})")});

    QVERIFY2(!m_client->getDGpuGrClockOffsetMHz().has_value(),
             "M-GUI-05: getDGpuGrClockOffsetMHz must reject -999 sentinel");
    QVERIFY2(!m_client->getDGpuMemClockOffsetMHz().has_value(),
             "M-GUI-05: getDGpuMemClockOffsetMHz must reject -999 sentinel");
  }

  // SystemMonitor asynchronous snapshot updates CPU/GPU/fan metrics and
  // preserves negative dGPU clock offsets without blocking or losing state on deactivate.
  void system_monitor_snapshot_updates_metrics_and_preserves_negative_clock_offsets() {
    control(QStringLiteral("TestVisualFixture"));
    control(QStringLiteral("TestDGpuInfo"),
            {QStringLiteral(
                R"({"temp":54,"coreFrequency":1850,"powerDraw":68.5,"computeUtilPct":12,"memoryUtilPct":6,"currentPstate":2,"grClockOffsetMHz":-120,"memClockOffsetMHz":-200})")});

    ucc::SystemMonitor monitor;
    QSignalSpy updatedSpy(&monitor, &ucc::SystemMonitor::metricsUpdated);
    QVERIFY(updatedSpy.isValid());

    monitor.setMonitoringActive(true);
    QVERIFY(monitor.monitoringActive());
    QTRY_VERIFY_WITH_TIMEOUT(updatedSpy.count() >= 1, 3000);

    QCOMPARE(monitor.cpuTemp(), QStringLiteral("52\u00b0C"));
    QCOMPARE(monitor.cpuFanSpeed(), QStringLiteral("31 %"));
    QCOMPARE(monitor.gpuFanSpeed(), QStringLiteral("31 %"));
    QCOMPARE(monitor.gpuTemp(), QStringLiteral("54\u00b0C"));
    QCOMPARE(monitor.gpuFrequency(), QStringLiteral("1850 MHz"));
    QCOMPARE(monitor.gpuPower(), QStringLiteral("68.5 W"));
    QCOMPARE(monitor.dGpuComputeUtil(), 12);
    QCOMPARE(monitor.dGpuMemoryUtil(), 6);
    QCOMPARE(monitor.dGpuPstate(), 2);
    QCOMPARE(monitor.dGpuGrClockOffset(), -120);
    QCOMPARE(monitor.dGpuMemClockOffset(), -200);

    monitor.setMonitoringActive(false);
    QVERIFY(!monitor.monitoringActive());
  }

  void customKeyboardProfileArrayJsonLoadsWithoutEmptyWarning() {
    control(QStringLiteral("TestReset"));
    control(
        QStringLiteral("TestCustomKeyboardProfiles"),
        {QStringLiteral(
            R"([{"id":"arr-kbd","name":"Array Keyboard","json":[{"red":180,"green":0,"blue":220,"brightness":255}]}])")});

    ucc::ProfileManager manager;
    const QString json = manager.getKeyboardProfile(QStringLiteral("arr-kbd"));
    QVERIFY2(!json.isEmpty() && json != QStringLiteral("{}"),
             "getKeyboardProfile must return serialized JSON for array-format custom keyboard profiles");

    const QJsonDocument doc = QJsonDocument::fromJson(json.toUtf8());
    QVERIFY(doc.isArray());
    const QJsonArray arr = doc.array();
    QCOMPARE(arr.size(), 1);
    const QJsonObject key = arr.at(0).toObject();
    QCOMPARE(key.value(QStringLiteral("red")).toInt(), 180);
    QCOMPARE(key.value(QStringLiteral("green")).toInt(), 0);
    QCOMPARE(key.value(QStringLiteral("blue")).toInt(), 220);
    QCOMPARE(key.value(QStringLiteral("brightness")).toInt(), 255);
  }

  void asyncOpSlotDisconnectAndDirtyInvariants() {
    // 1. Verify AsyncOpSlot state machine semantics (write vs read generations, busy, reset, and connEpoch).
    ucc::AsyncOpSlot slot;
    QVERIFY(!slot.busy);

    // beginRead() on an idle slot must leave busy == false.
    const quint64 r0 = slot.beginRead();
    QVERIFY(!slot.busy);
    QVERIFY(slot.isCurrentRead(r0));

    // begin() starts a write, marks busy == true, and fences prior reads.
    const quint64 w1 = slot.begin();
    QVERIFY(slot.busy);
    QVERIFY(slot.isCurrent(w1));
    QVERIFY(!slot.isCurrentRead(r0));

    // beginRead() while busy == true must NOT invalidate the in-flight write's gen or strand busy == true.
    const quint64 r1 = slot.beginRead();
    QVERIFY(slot.busy);
    QVERIFY(slot.isCurrent(w1));
    QVERIFY(slot.isCurrentRead(r1));
    const quint64 r2 = slot.beginRead();
    QVERIFY(slot.isCurrent(w1));
    QVERIFY(!slot.isCurrentRead(r1));
    QVERIFY(slot.isCurrentRead(r2));
    slot.finish(w1);
    QVERIFY(!slot.busy);

    // Stale write finish must not clear busy of a newer write; new write fences prior reads.
    const quint64 w2 = slot.begin();
    QVERIFY(slot.busy);
    QVERIFY(slot.isCurrent(w2));
    QVERIFY(!slot.isCurrent(w1));
    QVERIFY(!slot.isCurrentRead(r2));
    slot.finish(w1);
    QVERIFY(slot.busy);
    slot.finish(w2);
    QVERIFY(!slot.busy);

    // Disconnect reset invalidates both in-flight writes and reads and clears busy.
    const quint64 w3 = slot.begin();
    const quint64 r3 = slot.beginRead();
    QVERIFY(slot.busy);
    QVERIFY(slot.isCurrent(w3));
    QVERIFY(slot.isCurrentRead(r3));
    slot.reset();
    QVERIFY(!slot.busy);
    QVERIFY(!slot.isCurrent(w3));
    QVERIFY(!slot.isCurrentRead(r3));
    slot.finish(w3);
    QVERIFY(!slot.busy);

    // Verify connEpoch overloads: begin(epoch), beginRead(epoch), isCurrent(g, epoch),
    // isCurrentRead(g, epoch), finish(g, epoch), and reset(epoch).
    ucc::AsyncOpSlot epochSlot;
    const quint64 ew1 = epochSlot.begin(10);
    QVERIFY(epochSlot.busy);
    QVERIFY(epochSlot.isCurrent(ew1, 10));
    QVERIFY(!epochSlot.isCurrent(ew1, 9));
    QVERIFY(!epochSlot.isCurrent(ew1, 11));

    const quint64 er1 = epochSlot.beginRead(10);
    QVERIFY(epochSlot.busy);
    QVERIFY(epochSlot.isCurrent(ew1, 10));
    QVERIFY(epochSlot.isCurrentRead(er1, 10));
    QVERIFY(!epochSlot.isCurrentRead(er1, 11));

    // Wrong epoch finish must not clear busy; matching epoch finish clears busy.
    epochSlot.finish(ew1, 9);
    QVERIFY(epochSlot.busy);
    epochSlot.finish(ew1, 10);
    QVERIFY(!epochSlot.busy);

    // beginRead(epoch) on an idle slot keeps busy == false and tracks the new epoch.
    const quint64 er2 = epochSlot.beginRead(11);
    QVERIFY(!epochSlot.busy);
    QVERIFY(epochSlot.isCurrentRead(er2, 11));
    QVERIFY(!epochSlot.isCurrentRead(er2, 10));

    // reset(newEpoch) invalidates in-flight write and read across old and new epochs.
    const quint64 ew2 = epochSlot.begin(11);
    const quint64 er3 = epochSlot.beginRead(11);
    QVERIFY(epochSlot.busy);
    epochSlot.reset(12);
    QVERIFY(!epochSlot.busy);
    QVERIFY(!epochSlot.isCurrent(ew2, 11));
    QVERIFY(!epochSlot.isCurrent(ew2, 12));
    QVERIFY(!epochSlot.isCurrentRead(er3, 11));
    QVERIFY(!epochSlot.isCurrentRead(er3, 12));
    epochSlot.finish(ew2, 11);
    QVERIFY(!epochSlot.busy);

    // 2. Verify MainWindow disconnect resets all async op slots/flags while preserving dirty user edits.
    control(QStringLiteral("TestVisualFixture"));
    control(QStringLiteral("TestCustomProfiles"),
            {QStringLiteral(R"([{"id":"custom-dirty","name":"Custom Dirty","description":"Initial","fan":{"fanProfile":"fan-balanced"}}])")});

    ucc::MainWindow window;
    window.resize(1280, 960);
    window.show();

    auto *profileCombo = window.findChild<QComboBox *>(QStringLiteral("profileName"));
    QVERIFY(profileCombo != nullptr);
    QTRY_VERIFY_WITH_TIMEOUT(profileCombo->findData(QStringLiteral("custom-dirty")) >= 0, 3000);
    const int idx = profileCombo->findData(QStringLiteral("custom-dirty"));
    QVERIFY(idx >= 0);
    profileCombo->setCurrentIndex(idx);
    QCoreApplication::processEvents();

    QVERIFY(window.m_descriptionEdit != nullptr);
    window.m_descriptionEdit->setPlainText(QStringLiteral("Unsaved dirty edit"));
    window.m_keyboardProfileDirty = true;
    QVERIFY(window.m_profileChanged);

    // Simulate in-flight async operations across MainWindow slots and legacy flags.
    const quint64 applyGen = window.m_applyOp.begin();
    const quint64 fanApplyGen = window.m_fanApplyOp.begin();
    const quint64 fanMutGen = window.m_fanMutationOp.begin();
    const quint64 fanLoadGen = window.m_fanProfileLoadOp.beginRead();
    const quint64 powerGen = window.m_powerModeOp.begin();
    const quint64 muxGen = window.m_muxOp.begin();
    const quint64 modeBtnGen = window.m_modeButtonOp.begin();
    const quint64 saveGen = window.m_saveOp.begin();
    const quint64 kbMutGen = window.m_keyboardMutationOp.begin();
    window.m_capabilitiesInFlight = true;
    const quint64 capGen = ++window.m_capabilitiesGen;

    // Trigger disconnect.
    window.onUccdConnectionChanged(false);

    QVERIFY(!window.m_applyOp.busy && !window.m_applyOp.isCurrent(applyGen));
    QVERIFY(!window.m_fanApplyOp.busy && !window.m_fanApplyOp.isCurrent(fanApplyGen));
    QVERIFY(!window.m_fanMutationOp.busy && !window.m_fanMutationOp.isCurrent(fanMutGen));
    QVERIFY(!window.m_fanProfileLoadOp.isCurrentRead(fanLoadGen));
    QVERIFY(!window.m_powerModeOp.busy && !window.m_powerModeOp.isCurrent(powerGen));
    QVERIFY(!window.m_muxOp.busy && !window.m_muxOp.isCurrent(muxGen));
    QVERIFY(!window.m_modeButtonOp.busy && !window.m_modeButtonOp.isCurrent(modeBtnGen));
    QVERIFY(!window.m_saveOp.busy && !window.m_saveOp.isCurrent(saveGen));
    QVERIFY(!window.m_keyboardMutationOp.busy && !window.m_keyboardMutationOp.isCurrent(kbMutGen));
    QVERIFY(!window.m_capabilitiesInFlight && window.m_capabilitiesGen != capGen);
    QVERIFY(window.m_pendingApplyWatcher.isNull());
    QVERIFY(window.m_pendingFanApplyWatcher.isNull());

    // Dirty edits must survive disconnect and subsequent reconnect (including completed async reconnect reads).
    QVERIFY(window.m_profileChanged);
    QVERIFY(window.m_keyboardProfileDirty);
    QCOMPARE(window.m_descriptionEdit->toPlainText(), QStringLiteral("Unsaved dirty edit"));

    window.onUccdConnectionChanged(true);
    QTRY_VERIFY_WITH_TIMEOUT(!window.m_capabilitiesInFlight && window.m_systemInfoLoaded, 3000);
    QCoreApplication::processEvents(QEventLoop::AllEvents, 100);
    QVERIFY(window.m_profileChanged);
    QVERIFY(window.m_keyboardProfileDirty);
    QCOMPARE(window.m_descriptionEdit->toPlainText(), QStringLiteral("Unsaved dirty edit"));

    // 3. Verify FanControlTab and LightbarTab disconnect / owner-change reconnect resets via public API/signals.
    QVERIFY(window.m_fanControlTab != nullptr);
    window.m_fanControlTab->setMutationBusy(true);
    if (!ucc::readOnlyPreview)
      QVERIFY(!window.m_fanControlTab->copyButton()->isEnabled());
    Q_EMIT window.m_UccdClient->connectionStatusChanged(false);
    QCoreApplication::processEvents();
    QVERIFY(!window.m_fanControlTab->isRenameBusy());
    window.m_fanControlTab->updateButtonStates(false);
    if (!ucc::readOnlyPreview)
      QVERIFY(!window.m_fanControlTab->copyButton()->isEnabled());
    Q_EMIT window.m_UccdClient->connectionStatusChanged(true);
    QTRY_VERIFY_WITH_TIMEOUT(!window.m_capabilitiesInFlight && window.m_systemInfoLoaded, 3000);
    if (!ucc::readOnlyPreview)
      QTRY_VERIFY_WITH_TIMEOUT(window.m_fanControlTab->copyButton()->isEnabled(), 2000);

    // Direct disconnect/owner-change reset clears mutation-busy state cleanly.
    window.m_fanControlTab->setMutationBusy(true);
    if (!ucc::readOnlyPreview)
      QVERIFY(!window.m_fanControlTab->copyButton()->isEnabled());
    window.m_fanControlTab->resetAllAsyncOpsOnDisconnect();
    window.m_fanControlTab->updateButtonStates(true);
    QVERIFY(!window.m_fanControlTab->isRenameBusy());
    if (!ucc::readOnlyPreview)
      QVERIFY(window.m_fanControlTab->copyButton()->isEnabled());

    // LightbarTab disconnect and direct owner-change reconnect reload cleanly.
    ucc::LightbarTab lightbar(window.m_UccdClient.get());
    auto *lbSave = lightbar.findChild<QPushButton *>(QStringLiteral("saveLightbar"));
    auto *lbStatus = lightbar.findChild<QLabel *>(QStringLiteral("lightbarStatus"));
    auto *lbUsb = lightbar.findChild<QSpinBox *>(QStringLiteral("lightbarBrightness_type_c"));
    QVERIFY(lbSave != nullptr && lbStatus != nullptr && lbUsb != nullptr);
    QTRY_COMPARE_WITH_TIMEOUT(lbUsb->value(), 148, 3000);
    QTRY_VERIFY_WITH_TIMEOUT(lbStatus->text().contains(QStringLiteral("zones")), 3000);

    lbUsb->setValue(77);
    Q_EMIT window.m_UccdClient->connectionStatusChanged(false);
    QCoreApplication::processEvents();
    QVERIFY(!lbSave->isEnabled());
    QCOMPARE(lbStatus->text(), QStringLiteral("Lightbar status unavailable"));

    Q_EMIT window.m_UccdClient->connectionStatusChanged(true);
    QTRY_VERIFY_WITH_TIMEOUT(lbStatus->text().contains(QStringLiteral("zones")), 3000);
    QTRY_COMPARE_WITH_TIMEOUT(lbUsb->value(), 148, 3000);
    if (!ucc::readOnlyPreview)
      QVERIFY(lbSave->isEnabled());

    // Owner-change reconnect (connectionStatusChanged(true) without prior false) also resets and reloads.
    lbUsb->setValue(88);
    Q_EMIT window.m_UccdClient->connectionStatusChanged(true);
    QTRY_COMPARE_WITH_TIMEOUT(lbUsb->value(), 148, 3000);
    QTRY_VERIFY_WITH_TIMEOUT(lbStatus->text().contains(QStringLiteral("zones")), 3000);
    if (!ucc::readOnlyPreview)
      QVERIFY(lbSave->isEnabled());
  }

  // R7-W4-1: FanControlTab must fence in-flight pollWaterCoolerStatus() replies
  // when manual pump/fan writes start, and skip starting new polls while writes are busy.
  void r7_w4_1_fan_control_tab_fences_stale_water_cooler_poll_race() {
    if (ucc::readOnlyPreview)
      QSKIP("Manual water cooler writes are disabled in read-only preview mode");

    const int v7 = static_cast<int>(ucc::PumpVoltage::V7);
    const int v11 = static_cast<int>(ucc::PumpVoltage::V11);
    control(QStringLiteral("TestWaterCoolerTelemetry"), {true, v7, 20, 0, 0});

    ucc::FanControlTab tab(m_client.get(), m_profiles.get(), true);
    tab.setWaterCoolerEnabled(true);
    tab.setWaterCoolerAutoControl(false);
    auto *coolingPages = tab.findChild<QTabWidget *>(QStringLiteral("coolingPages"));
    QVERIFY(coolingPages != nullptr);
    coolingPages->setCurrentIndex(1);
    tab.resize(1000, 700);
    tab.show();

    QComboBox *pumpCombo = nullptr;
    for (auto *combo : coolingPages->widget(1)->findChildren<QComboBox *>()) {
      if (combo->findText(QStringLiteral("11V")) >= 0) {
        pumpCombo = combo;
        break;
      }
    }
    QSlider *fanSlider = nullptr;
    for (auto *slider : coolingPages->widget(1)->findChildren<QSlider *>()) {
      if (slider->maximum() == 100) {
        fanSlider = slider;
        break;
      }
    }
    QVERIFY(pumpCombo != nullptr);
    QVERIFY(fanSlider != nullptr);

    // Wait for initial poll to hydrate connected state and enable manual controls.
    QTRY_VERIFY_WITH_TIMEOUT(pumpCombo->isEnabled() && fanSlider->isEnabled(), 3000);
    QTRY_COMPARE_WITH_TIMEOUT(pumpCombo->currentData().toInt(), v7, 3000);
    QTRY_COMPARE_WITH_TIMEOUT(fanSlider->value(), 20, 3000);
    pumpCombo->clearFocus();
    fanSlider->clearFocus();

    // Launch a delayed poll that captures stale (v7, 20%) values in flight.
    control(QStringLiteral("TestWaterCoolerTelemetry"), {true, v7, 20, 300, 0});
    coolingPages->setCurrentIndex(0);
    coolingPages->setCurrentIndex(1);
    QTest::qWait(40);

    // Issue manual pump and fan writes while the stale poll is still in flight.
    const int v11Idx = pumpCombo->findData(v11);
    QVERIFY(v11Idx >= 0);
    pumpCombo->setCurrentIndex(v11Idx);
    fanSlider->setValue(80);
    pumpCombo->clearFocus();
    fanSlider->clearFocus();

    QTRY_VERIFY_WITH_TIMEOUT(pumpCombo->isEnabled() && fanSlider->isEnabled(), 3000);
    QTRY_VERIFY_WITH_TIMEOUT(
        stats()["writes"].toArray().contains(QStringLiteral("SetWaterCoolerPumpVoltage")) &&
            stats()["writes"].toArray().contains(QStringLiteral("SetWaterCoolerFanSpeed")),
        3000);

    // Let the delayed stale poll reply arrive; it must not overwrite the user's selections.
    QTest::qWait(450);
    QCOMPARE(pumpCombo->currentData().toInt(), v11);
    QCOMPARE(fanSlider->value(), 80);

    // While a manual write is busy, pollWaterCoolerStatus() must skip launching a new poll.
    control(QStringLiteral("TestWaterCoolerTelemetry"), {true, v11, 80, 0, 300});
    const int pollsBefore = stats()["wcPollCount"].toInt();
    fanSlider->setValue(60);
    QVERIFY(!fanSlider->isEnabled());
    coolingPages->setCurrentIndex(0);
    coolingPages->setCurrentIndex(1);
    QTest::qWait(60);
    QCOMPARE(stats()["wcPollCount"].toInt(), pollsBefore);

    QTRY_VERIFY_WITH_TIMEOUT(fanSlider->isEnabled(), 3000);
    QCOMPARE(fanSlider->value(), 60);
  }

  void testGlobalAsyncReadConcurrencyCapAndConsumerCleanup() {
    control(QStringLiteral("TestReadDelayMs"), {40});

    int completedDirect = 0;
    int validJsonReplies = 0;
    int completedBatches = 0;
    bool trailingDone = false;
    QObject scope;

    constexpr int kDirectCalls = 18;
    for (int i = 0; i < kDirectCalls; ++i) {
      const QString method = (i % 2 == 0)
          ? QStringLiteral("GetAvailableGovernors")
          : QStringLiteral("GetAvailableEPPs");
      ucc::readUccdAsync(&scope, method, {}, [&completedDirect, &validJsonReplies](std::optional<QVariant> val) {
        ++completedDirect;
        if (val && QJsonDocument::fromJson(val->toString().toUtf8()).isArray())
          ++validJsonReplies;
      });
    }

    for (int b = 0; b < 2; ++b) {
      ucc::readUccdBatch(
          &scope,
          {QStringLiteral("GetAvailableGovernors"), QStringLiteral("GetAvailableEPPs"),
           QStringLiteral("GetAvailableGovernors"), QStringLiteral("GetAvailableEPPs")},
          [&completedBatches](const QVariantMap &values) {
            if (values.size() >= 2)
              ++completedBatches;
          });
    }

    // Queue reads on a short-lived consumer and delete it immediately to ensure
    // mid-flight and queued slot releases never stall the global scheduler.
    auto *ephemeral = new QObject(&scope);
    for (int j = 0; j < 4; ++j) {
      ucc::readUccdAsync(ephemeral, QStringLiteral("GetAvailableGovernors"), {}, [](std::optional<QVariant>) {});
    }
    delete ephemeral;

    // Issue one more read after ephemeral deletion to prove slots were cleanly freed.
    ucc::readUccdAsync(&scope, QStringLiteral("GetAvailableEPPs"), {}, [&trailingDone](std::optional<QVariant> val) {
      trailingDone = val.has_value();
    });

    QTRY_VERIFY_WITH_TIMEOUT(
        completedDirect == kDirectCalls && completedBatches == 2 && trailingDone, 5000);
    QCOMPARE(validJsonReplies, kDirectCalls);
    const int maxConcurrent = stats()["maxConcurrentReads"].toInt();
    QVERIFY2(maxConcurrent > 0 && maxConcurrent <= ucc::detail::kMaxGlobalAsyncReadsInFlight,
             qPrintable(QStringLiteral("Expected 1 <= maxConcurrentReads <= %1, got %2")
                            .arg(ucc::detail::kMaxGlobalAsyncReadsInFlight)
                            .arg(maxConcurrent)));
  }

  void testAsyncReadCancelQueuedOverflowAndBatchGenerationFence() {
    control(QStringLiteral("TestReadDelayMs"), {80});

    int inFlightCompleted = 0;
    int queuedNulloptCount = 0;
    int queuedTotalCount = 0;
    int ephemeralFired = 0;
    int batchCompletions = 0;
    int batchValuesSize = -1;
    int overflowNullopt = 0;
    int overflowCompleted = 0;
    QObject scope;

    // 1. Saturate in-flight slots, enqueue extra direct reads + an ephemeral consumer +
    //    a multi-method batch, then cancelQueued(). Verify queued (non-reentrant) nullopt
    //    delivery, QPointer consumer cleanup, and single generation-fenced batch completion.
    constexpr int kSaturateCalls = static_cast<int>(ucc::detail::kMaxGlobalAsyncReadsInFlight);
    for (int i = 0; i < kSaturateCalls; ++i) {
      ucc::readUccdAsync(&scope, QStringLiteral("GetAvailableGovernors"), {},
                         [&inFlightCompleted](std::optional<QVariant>) { ++inFlightCompleted; });
    }

    constexpr int kQueuedDirect = 4;
    for (int i = 0; i < kQueuedDirect; ++i) {
      ucc::readUccdAsync(&scope, QStringLiteral("GetAvailableEPPs"), {},
                         [&queuedNulloptCount, &queuedTotalCount](std::optional<QVariant> val) {
                           ++queuedTotalCount;
                           if (!val.has_value()) ++queuedNulloptCount;
                         });
    }

    auto *ephemeral = new QObject(&scope);
    ucc::readUccdAsync(ephemeral, QStringLiteral("GetAvailableEPPs"), {},
                       [&ephemeralFired](std::optional<QVariant>) { ++ephemeralFired; });

    QStringList batchMethods;
    for (int i = 0; i < 10; ++i) {
      batchMethods.append((i % 2 == 0) ? QStringLiteral("GetAvailableGovernors")
                                       : QStringLiteral("GetAvailableEPPs"));
    }
    ucc::readUccdBatch(&scope, batchMethods,
                       [&batchCompletions, &batchValuesSize](const QVariantMap &values) {
                         ++batchCompletions;
                         batchValuesSize = values.size();
                       });

    ucc::detail::AsyncReadScheduler::instance().cancelQueued();
    // Queued callbacks must NOT have fired synchronously (no re-entrancy during cancelQueued).
    QCOMPARE(queuedTotalCount, 0);
    QCOMPARE(batchCompletions, 0);
    QVERIFY(ucc::detail::AsyncReadScheduler::instance().queue.empty());

    // Delete ephemeral consumer before the queued deliverNullopt executes.
    delete ephemeral;

    QTRY_VERIFY_WITH_TIMEOUT(
        inFlightCompleted == kSaturateCalls && queuedTotalCount == kQueuedDirect &&
            batchCompletions == 1,
        5000);
    QCOMPARE(queuedNulloptCount, kQueuedDirect);
    QCOMPARE(ephemeralFired, 0);
    QCOMPARE(batchValuesSize, 0);

    // 2. Overflow queue beyond kMaxQueuedAsyncReads and verify evicted entries are delivered
    //    asynchronously as std::nullopt without exceeding kMaxQueuedAsyncReads.
    constexpr int kOverflowExtra = 4;
    const int kTotalOverflowCalls =
        static_cast<int>(ucc::detail::kMaxGlobalAsyncReadsInFlight +
                         ucc::detail::kMaxQueuedAsyncReads) +
        kOverflowExtra;
    for (int i = 0; i < kTotalOverflowCalls; ++i) {
      ucc::readUccdAsync(&scope, QStringLiteral("GetAvailableGovernors"), {},
                         [&overflowNullopt, &overflowCompleted](std::optional<QVariant> val) {
                           ++overflowCompleted;
                           if (!val.has_value()) ++overflowNullopt;
                         });
    }
    QVERIFY(ucc::detail::AsyncReadScheduler::instance().queue.size() <=
            ucc::detail::kMaxQueuedAsyncReads);
    QCOMPARE(overflowCompleted, 0);

    ucc::detail::AsyncReadScheduler::instance().cancelQueued();
    control(QStringLiteral("TestReadDelayMs"), {0});
    QTRY_VERIFY_WITH_TIMEOUT(overflowCompleted == kTotalOverflowCalls, 5000);
    QCOMPARE(overflowNullopt, static_cast<int>(ucc::detail::kMaxQueuedAsyncReads) + kOverflowExtra);
  }

  void testLegacyFanNameSelectsSameCurveInBothEditors() {
    control(QStringLiteral("TestVisualFixture"));
    control(QStringLiteral("TestBuiltinFanProfiles"),
            {QStringLiteral(R"([{"id":"fan-silent","name":"Silent"},{"id":"fan-balanced","name":"Balanced"}])")});
    control(QStringLiteral("TestCustomFanProfiles"),
            {QStringLiteral(R"([{"id":"custom-curve","name":"max perfomance","json":{
                "tableCPU":[{"temp":40,"speed":30},{"temp":85,"speed":100}],
                "tableGPU":[{"temp":40,"speed":35},{"temp":80,"speed":100}]}}])")});
    const auto profile = QStringLiteral(R"({"id":"custom-ac","name":"AC",
        "fan":{"fanProfile":"max perfomance","sameSpeed":false}})");
    control(QStringLiteral("TestCustomProfiles"), {QStringLiteral("[") + profile + "]"});
    control(QStringLiteral("TestActiveProfile"), {profile});

    ucc::MainWindow window;
    window.show();
    const auto id = QStringLiteral("custom-curve");
    QTRY_COMPARE_WITH_TIMEOUT(window.m_profileFanProfileCombo->currentData().toString(), id, 3000);
    QCOMPARE(window.m_fanControlTab->fanProfileCombo()->currentData().toString(), id);
    QCOMPARE(window.m_currentFanProfile, id);
    QVERIFY(!window.m_sameFanSpeedCheckBox->isChecked());
    const auto &cpu = window.m_fanControlTab->cpuEditor()->points();
    const auto &gpu = window.m_fanControlTab->gpuEditor()->points();
    QCOMPARE(cpu.size(), 2);
    QCOMPARE(gpu.size(), 2);
    QCOMPARE(cpu.last().temp, 85.0);
    QCOMPARE(gpu.first().duty, 35.0);

    const auto fan = QJsonDocument::fromJson(window.buildProfileJSON().toUtf8())
                         .object().value("fan").toObject();
    QCOMPARE(fan.value("fanProfile").toString(), id);
    QCOMPARE(fan.value("sameSpeed"), QJsonValue(false));
    QCOMPARE(fan.value("tableCPU").toArray().size(), 2);
    QCOMPARE(fan.value("tableGPU").toArray().size(), 2);
    QCOMPARE(fan.value("tableCPU").toArray().last().toObject().value("temp").toInt(), 85);
    QCOMPARE(fan.value("tableGPU").toArray().first().toObject().value("speed").toInt(), 35);
  }

  void testMissingFanProfileSurvivesReloadAndSave() {
    control(QStringLiteral("TestVisualFixture"));
    control(QStringLiteral("TestBuiltinFanProfiles"),
            {QStringLiteral(R"([{"id":"fan-silent","name":"Silent"},{"id":"fan-balanced","name":"Balanced"}])")});
    const auto profile = QStringLiteral(R"({"id":"custom-ac","name":"AC",
        "fan":{"fanProfile":"old-fan","sameSpeed":false,
               "tableCPU":[{"temp":40,"speed":30},{"temp":85,"speed":100}],
               "tableGPU":[{"temp":40,"speed":35},{"temp":80,"speed":100}]}})");
    control(QStringLiteral("TestCustomProfiles"), {QStringLiteral("[") + profile + "]"});
    control(QStringLiteral("TestActiveProfile"), {profile});

    ucc::MainWindow window;
    window.show();
    QTRY_COMPARE_WITH_TIMEOUT(window.m_currentLoadedProfile, QStringLiteral("custom-ac"), 3000);
    auto *combo = window.m_profileFanProfileCombo;
    QVERIFY(combo->count() > 0);
    QCOMPARE(combo->currentIndex(), -1);
    window.reloadFanProfiles(false);
    QCOMPARE(combo->currentIndex(), -1);

    const auto original = QJsonDocument::fromJson(profile.toUtf8()).object().value("fan").toObject();
    const auto saved = QJsonDocument::fromJson(window.buildProfileJSON().toUtf8())
                           .object().value("fan").toObject();
    for (const auto &key : original.keys())
      QCOMPARE(saved.value(key), original.value(key));
  }

  void testEmptyGovernorAndEppCombosRecoverOnProfileLoad() {
    control(QStringLiteral("TestVisualFixture"));
    control(QStringLiteral("TestCustomProfiles"),
            {QStringLiteral(R"([
              {"id":"prof-a","name":"Profile A","cpu":{"governor":"performance","energyPerformancePreference":"balance_performance"}},
              {"id":"prof-b","name":"Profile B","cpu":{"governor":"powersave","energyPerformancePreference":"power"}}
            ])")});
    control(QStringLiteral("TestActiveProfile"),
            {QStringLiteral(R"({"id":"prof-a","name":"Profile A"})")});
    control(QStringLiteral("TestFailGovernorEpp"), {true});

    ucc::MainWindow window;
    window.resize(1280, 960);
    window.show();

    auto *nav = window.findChild<QListWidget *>(QStringLiteral("navigation"));
    QVERIFY(nav != nullptr);
    nav->setCurrentRow(1);

    auto *profileCombo = window.findChild<QComboBox *>(QStringLiteral("profileName"));
    QVERIFY(profileCombo != nullptr);
    QTRY_VERIFY_WITH_TIMEOUT(profileCombo->findData(QStringLiteral("prof-b")) >= 0, 3000);

    auto *govCombo = window.findChild<QComboBox *>(QStringLiteral("cpuGovernor"));
    auto *eppCombo = window.findChild<QComboBox *>(QStringLiteral("cpuEpp"));
    QVERIFY(govCombo != nullptr);
    QVERIFY(eppCombo != nullptr);
    QTest::qWait(150);
    QCOMPARE(govCombo->count(), 0);
    QCOMPARE(eppCombo->count(), 0);

    // Clear simulated Polkit Read-limit failure and switch profile: loadProfileDetails()
    // must automatically recover both empty dropdowns and select Profile B's values.
    control(QStringLiteral("TestFailGovernorEpp"), {false});
    const int idxB = profileCombo->findData(QStringLiteral("prof-b"));
    QVERIFY(idxB >= 0);
    profileCombo->setCurrentIndex(idxB);

    QTRY_VERIFY_WITH_TIMEOUT(govCombo->count() >= 2 && eppCombo->count() >= 4, 3000);
    QCOMPARE(govCombo->currentData().toString(), QStringLiteral("powersave"));
    QCOMPARE(eppCombo->currentData().toString(), QStringLiteral("power"));
  }

  void testR7_1ActiveProfileJsonOverridesStateMap() {
    control(QStringLiteral("TestDefaultProfiles"),
            {QStringLiteral(R"([
              {"id":"powersave","name":"Power Save"},
              {"id":"prof-b","name":"Profile B"}
            ])")});
    control(QStringLiteral("TestStateMap"),
            {QStringLiteral(R"({"power_bat":"powersave","power_ac":"powersave"})")});
    control(QStringLiteral("TestPowerState"), {QStringLiteral("power_bat")});
    control(QStringLiteral("TestActiveProfile"),
            {QStringLiteral(R"json({"id":"unapplied","name":"Hardware Baseline (Unapplied)"})json")});

    ucc::ProfileManager pm(m_client.get(), nullptr, /*deferInitialLoad=*/true);
    QSignalSpy refreshSpy(&pm, &ucc::ProfileManager::refreshCompleted);
    pm.refreshAsync(true);
    QTRY_VERIFY_WITH_TIMEOUT(refreshSpy.count() >= 1, 3000);

    // Live GetActiveProfileJSON ("unapplied") must take precedence over stateMap ("powersave").
    QCOMPARE(pm.activeProfileId(), QStringLiteral("unapplied"));
    QCOMPARE(pm.activeProfileName(), QStringLiteral("Hardware Baseline (Unapplied)"));
    QVERIFY(pm.activeProfileSnapshot(QStringLiteral("unapplied")).has_value());
    QVERIFY(!pm.activeProfileSnapshot(QStringLiteral("powersave")).has_value());

    // Synchronous refresh() must also preserve live GetActiveProfileJSON over stateMap.
    pm.refresh(true);
    QCOMPARE(pm.activeProfileId(), QStringLiteral("unapplied"));
    QCOMPARE(pm.activeProfileName(), QStringLiteral("Hardware Baseline (Unapplied)"));
    QVERIFY(pm.activeProfileSnapshot(QStringLiteral("unapplied")).has_value());

    // PowerStateChanged without ProfileChanged must NOT overwrite activeProfileId from stateMap.
    control(QStringLiteral("TestEmitPowerStateChanged"), {QStringLiteral("power_bat")});
    QTest::qWait(150);
    QCOMPARE(pm.activeProfileId(), QStringLiteral("unapplied"));
    QCOMPARE(pm.activeProfileName(), QStringLiteral("Hardware Baseline (Unapplied)"));

    // Separate case: GetActiveProfileJSON returns another profile B while stateMap still points to powersave.
    control(QStringLiteral("TestActiveProfile"),
            {QStringLiteral(R"({"id":"prof-b","name":"Profile B"})")});
    refreshSpy.clear();
    pm.refreshAsync(true);
    QTRY_VERIFY_WITH_TIMEOUT(refreshSpy.count() >= 1, 3000);

    QCOMPARE(pm.activeProfileId(), QStringLiteral("prof-b"));
    QCOMPARE(pm.activeProfileName(), QStringLiteral("Profile B"));
    QVERIFY(pm.activeProfileSnapshot(QStringLiteral("prof-b")).has_value());

    control(QStringLiteral("TestEmitPowerStateChanged"), {QStringLiteral("power_bat")});
    QTest::qWait(150);
    QCOMPARE(pm.activeProfileId(), QStringLiteral("prof-b"));
    QCOMPARE(pm.activeProfileName(), QStringLiteral("Profile B"));
  }

  void testR7_3DashboardActiveProfileLabelLifecycle() {
    control(QStringLiteral("TestDefaultProfiles"),
            {QStringLiteral(R"([{"id":"powersave","name":"Power Save"}])")});
    control(QStringLiteral("TestActiveProfile"),
            {QStringLiteral(R"json({"id":"unapplied","name":"Hardware Baseline (Unapplied)"})json")});

    ucc::ProfileManager pm(m_client.get(), nullptr, /*deferInitialLoad=*/true);
    ucc::DashboardTab tab(nullptr, &pm, false);

    auto *label = tab.findChild<QLabel *>(QStringLiteral("sectionTitle"));
    QVERIFY(label != nullptr);

    // At startup with deferInitialLoad=true (empty active profile), show em-dash instead of blank text.
    QCOMPARE(label->text(), QStringLiteral("—"));

    // Loading an unknown/unapplied profile leaves activeProfileIndex == -1, so DashboardTab
    // must update via ProfileManager::activeProfileChanged.
    pm.refreshAsync(true);
    QTRY_COMPARE_WITH_TIMEOUT(label->text(), QStringLiteral("Hardware Baseline (Unapplied)"), 3000);

    // On daemon disconnect, revert label to em-dash.
    emit m_client->connectionStatusChanged(false);
    QCOMPARE(label->text(), QStringLiteral("—"));

    // On reconnect, ProfileManager reloads and DashboardTab restores the active profile name.
    emit m_client->connectionStatusChanged(true);
    QTRY_COMPARE_WITH_TIMEOUT(label->text(), QStringLiteral("Hardware Baseline (Unapplied)"), 3000);
  }

  void testR10_1SetActiveCustomProfileUsesSetActiveProfile() {
    control(QStringLiteral("TestDefaultProfiles"),
            {QStringLiteral(R"([{"id":"powersave","name":"Power Save"}])")});
    control(QStringLiteral("TestCustomProfiles"),
            {QStringLiteral(R"([{"id":"custom-gaming","name":"Custom Gaming"}])")});
    control(QStringLiteral("TestActiveProfile"),
            {QStringLiteral(R"({"id":"powersave","name":"Power Save"})")});

    ucc::ProfileManager pm(m_client.get(), nullptr, /*deferInitialLoad=*/true);
    QSignalSpy refreshSpy(&pm, &ucc::ProfileManager::refreshCompleted);
    pm.refreshAsync(true);
    QTRY_VERIFY_WITH_TIMEOUT(refreshSpy.count() >= 1, 3000);

    pm.setActiveProfile(QStringLiteral("custom-gaming"));

    QTRY_VERIFY_WITH_TIMEOUT(
        stats().value(QStringLiteral("writes")).toArray().contains(QStringLiteral("SetActiveProfile")),
        3000);
    const QJsonArray writes = stats().value(QStringLiteral("writes")).toArray();
    QVERIFY(writes.contains(QStringLiteral("SetActiveProfile")));
    QVERIFY(!writes.contains(QStringLiteral("ApplyProfile")));
  }

  void testUcc25LightbarAndLogoSaveFeedbackStates() {
    const QString lightbarSettings = QStringLiteral(R"json({
      "managed": true,
      "silent_mode": false,
      "welcome_anim": false,
      "power_settings": {
        "ac": {"enabled": true, "brightness_val": 128, "mode": "Pulse (stays on)", "color_mode": "Auto"},
        "type_c": {"enabled": true, "brightness_val": 128, "mode": "Pulse (stays on)", "color_mode": "Auto"},
        "bat": {"enabled": false, "brightness_val": 64, "mode": "Pulse (stays on)", "color_mode": "Auto"}
      },
      "lid_logo": {"enabled": true, "brightness": 200, "color": [255, 255, 255]}
    })json");
    control(QStringLiteral("TestLightbarSettings"), {lightbarSettings});
    control(QStringLiteral("TestLightbarStatus"),
            {QStringLiteral(R"({"available":false,"hasLidLogo":false,"ok":true})")});

    // 1. LightbarTab: 4 distinct honest states on save ok == true
    ucc::LightbarTab lightbar(m_client.get());
    auto *lbSave = lightbar.findChild<QPushButton *>(QStringLiteral("saveLightbar"));
    auto *lbReload = findButtonByText(&lightbar, QStringLiteral("Reload"));
    QVERIFY(lbSave != nullptr);
    QVERIFY(lbReload != nullptr);
    QTRY_VERIFY_WITH_TIMEOUT(lbSave->isEnabled(), 3000);

    QSignalSpy lbMsg(&lightbar, &ucc::LightbarTab::message);

    // State B: hardware not detected (available == false)
    lbSave->click();
    QTRY_COMPARE_WITH_TIMEOUT(lbMsg.count(), 1, 3000);
    QCOMPARE(lbMsg.takeFirst().at(0).toString(),
             QStringLiteral("Lightbar settings saved (hardware not detected)"));
    QTRY_VERIFY_WITH_TIMEOUT(lbSave->isEnabled(), 3000);

    // State A: status read error / empty status
    control(QStringLiteral("TestFailLightbarStatus"), {true});
    lbSave->click();
    QTRY_COMPARE_WITH_TIMEOUT(lbMsg.count(), 1, 3000);
    QCOMPARE(lbMsg.takeFirst().at(0).toString(),
             QStringLiteral("Lightbar settings saved (hardware status unavailable)"));

    // Recover status & test State C: hardware available, ok == false with error
    control(QStringLiteral("TestFailLightbarStatus"), {false});
    control(QStringLiteral("TestLightbarStatus"),
            {QStringLiteral(R"({"available":true,"ok":false,"error":"I/O timeout","zones":1,"maxBrightness":255,"mode":"ac","managed":true})")});
    lbReload->click();
    QTRY_VERIFY_WITH_TIMEOUT(lbSave->isEnabled(), 3000);

    lbSave->click();
    QTRY_COMPARE_WITH_TIMEOUT(lbMsg.count(), 1, 3000);
    QCOMPARE(lbMsg.takeFirst().at(0).toString(),
             QStringLiteral("Lightbar settings saved, but hardware apply failed: I/O timeout"));
    QTRY_VERIFY_WITH_TIMEOUT(lbSave->isEnabled(), 3000);

    // State C (without error text / missing ok field)
    control(QStringLiteral("TestLightbarStatus"),
            {QStringLiteral(R"({"available":true,"zones":1,"maxBrightness":255,"mode":"ac","managed":true})")});
    lbSave->click();
    QTRY_COMPARE_WITH_TIMEOUT(lbMsg.count(), 1, 3000);
    QCOMPARE(lbMsg.takeFirst().at(0).toString(),
             QStringLiteral("Lightbar settings saved, but hardware apply failed"));
    QTRY_VERIFY_WITH_TIMEOUT(lbSave->isEnabled(), 3000);

    // State D: hardware available && ok == true
    control(QStringLiteral("TestLightbarStatus"),
            {QStringLiteral(R"({"available":true,"ok":true,"zones":1,"maxBrightness":255,"mode":"ac","managed":true})")});
    lbSave->click();
    QTRY_COMPARE_WITH_TIMEOUT(lbMsg.count(), 1, 3000);
    QCOMPARE(lbMsg.takeFirst().at(0).toString(),
             QStringLiteral("Lightbar settings saved and applied"));

    // 2. LogoTab: 4 distinct honest states on save ok == true
    control(QStringLiteral("TestLightbarStatus"),
            {QStringLiteral(R"({"available":true,"hasLidLogo":true,"ok":true})")});
    ucc::LogoTab logo(m_client.get());
    auto *logoSave = logo.findChild<QPushButton *>(QStringLiteral("saveLidLogo"));
    auto *logoReload = findButtonByText(&logo, QStringLiteral("Reload"));
    QVERIFY(logoSave != nullptr);
    QVERIFY(logoReload != nullptr);
    QTRY_VERIFY_WITH_TIMEOUT(logoSave->isEnabled(), 3000);

    QSignalSpy logoMsg(&logo, &ucc::LogoTab::message);

    // State D: hasLidLogo == true && ok == true
    logoSave->click();
    QTRY_COMPARE_WITH_TIMEOUT(logoMsg.count(), 1, 3000);
    QCOMPARE(logoMsg.takeFirst().at(0).toString(),
             QStringLiteral("Lid logo settings saved and applied"));
    QTRY_VERIFY_WITH_TIMEOUT(logoSave->isEnabled(), 3000);

    // State C: hasLidLogo == true && ok == false with error
    control(QStringLiteral("TestLightbarStatus"),
            {QStringLiteral(R"({"available":true,"hasLidLogo":true,"ok":false,"error":"LED write failed"})")});
    logoSave->click();
    QTRY_COMPARE_WITH_TIMEOUT(logoMsg.count(), 1, 3000);
    QCOMPARE(logoMsg.takeFirst().at(0).toString(),
             QStringLiteral("Lid logo settings saved, but hardware apply failed: LED write failed"));
    QTRY_VERIFY_WITH_TIMEOUT(logoSave->isEnabled(), 3000);

    // State B: hasLidLogo == false
    control(QStringLiteral("TestLightbarStatus"),
            {QStringLiteral(R"({"available":true,"hasLidLogo":false,"ok":true})")});
    logoSave->click();
    QTRY_COMPARE_WITH_TIMEOUT(logoMsg.count(), 1, 3000);
    QCOMPARE(logoMsg.takeFirst().at(0).toString(),
             QStringLiteral("Lid logo settings saved (hardware not detected)"));

    // Re-enable LogoTab to test State A: status unavailable
    control(QStringLiteral("TestLightbarStatus"),
            {QStringLiteral(R"({"available":true,"hasLidLogo":true,"ok":true})")});
    logoReload->click();
    QTRY_VERIFY_WITH_TIMEOUT(logoSave->isEnabled(), 3000);

    control(QStringLiteral("TestFailLightbarStatus"), {true});
    logoSave->click();
    QTRY_COMPARE_WITH_TIMEOUT(logoMsg.count(), 1, 3000);
    QCOMPARE(logoMsg.takeFirst().at(0).toString(),
             QStringLiteral("Lid logo settings saved (hardware status unavailable)"));
  }
};

int main(int argc, char **argv) {
  for (int i = 1; i + 1 < argc; ++i) {
    if (QString::fromLocal8Bit(argv[i]) == QStringLiteral("--probe-sysfs-eacces")) {
      SysfsNode<int> node(argv[i + 1]);
      return node.isAvailable() ? 1 : 0;
    }
  }

  QApplication app(argc, argv);
  ucc::FluentTheme::apply(app);
  if (app.arguments().contains(QStringLiteral("--probe-hardware-tab-null-parent"))) {
    ucc::SystemMonitor monitor;
    ucc::HardwareTab tab(&monitor, nullptr);
    Q_UNUSED(tab);
    return 0;
  }
  if (app.arguments().contains(QStringLiteral("--probe-n13-keyboard-visualizer"))) {
    QElapsedTimer timer;
    timer.start();
    ucc::KeyboardVisualizerWidget visualizer(126, 50, nullptr, false);
    const qint64 elapsedMs = timer.elapsed();
    Q_UNUSED(visualizer);
    QTextStream(stdout) << "ELAPSED_MS=" << elapsedMs << '\n' << Qt::flush;
    return 0;
  }
  if (app.arguments().contains(QStringLiteral("--serve"))) {
    ReproAuditDaemon service;
    auto bus = QDBusConnection::systemBus();
    if (!bus.registerVirtualObject(QStringLiteral("/com/uniwill/uccd"), &service) ||
        !bus.registerService(QStringLiteral("com.uniwill.uccd"))) {
      return 2;
    }
    QTextStream(stdout) << "READY\n" << Qt::flush;
    return app.exec();
  }

  TestRepro1d07126Gui test;
  return QTest::qExec(&test, argc, argv);
}

#include "test_gui_regressions.moc"
