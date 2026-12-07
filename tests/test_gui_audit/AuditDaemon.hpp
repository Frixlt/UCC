// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once

#include <QtTest>
#include <QApplication>
#include <QStatusBar>
#include <QTabBar>
#include <QDBusVirtualObject>
#include <QDBusConnection>
#include <QDBusMessage>
#include <QProcess>
#include <QJsonDocument>
#include <QJsonObject>
#include <QJsonArray>
#include <QTimer>
#include <QFile>
#include <QTemporaryDir>
#include <QDir>
#include <QVariantAnimation>
#include <QScrollArea>
#include <QScrollBar>
#include <QSlider>
#include <QColorDialog>
#include <QScopeGuard>
#include "FanControlTab.hpp"
#include "NotificationCenter.hpp"
#include "version.h"
#include "AppLogging.hpp"
#include <QDesktopServices>
#include <QTextBrowser>
#include "MainWindow.hpp"
#include "SessionProcessesWidget.hpp"
#include "DesktopTray.hpp"
#include "DesktopPreferences.hpp"
#include <QSettings>
#include <QMessageBox>
#include "FluentTheme.hpp"
#include "../GuiVisualFixture.hpp"
#include "DashboardTab.hpp"
#include "MonitorTab.hpp"
#include "SystemMonitor.hpp"
#include "BatterySettingsWidget.hpp"


class AuditDaemon : public QDBusVirtualObject {
  QJsonArray writes;
  QJsonObject reads,completedReads;
  QString runtimeProfile,lastAppliedProfile,lastDeviceSettings,lastLightbar,driverHealth;
  bool failReads=false,failControl=false,legacyLightbar=false;
  bool visualFixture=false;
  bool coolerAuto=false;
  bool coolerEnabled=false;
  bool chargeWindowTest=false;
  bool ctgpTest=false,ctgpSupported=false,ctgpAvailable=false;
  int ctgpDefault=0,ctgpMax=0;
  int chargeStart=40,chargeEnd=80;
  int applyDelayMs=0,readDelayMs=0,profileReadDelayMs=0;
  int inFlight=0,maxInFlight=0;
  int lastWaterCoolerLedR=-1,lastWaterCoolerLedG=-1,lastWaterCoolerLedB=-1,lastWaterCoolerLedMode=-1;
  quint64 resetGen=0;
  static bool isProfileReadMethod(const QString &m) {
    return m=="GetActiveProfileJSON" || m=="GetDefaultProfilesJSON" || m=="GetCustomProfilesJSON"
      || m=="GetSettingsJSON" || m=="GetPowerState" || m=="GetFanProfileNames" || m=="GetFanProfile"
      || m=="GetCustomFanProfilesJSON" || m=="GetCustomKeyboardProfilesJSON" || m=="ODMPowerLimitsJSON";
  }
  int effectiveReadDelay(const QString &m) const {
    return isProfileReadMethod(m) ? std::max(readDelayMs, profileReadDelayMs) : readDelayMs;
  }
  void sendReadReply(const QDBusMessage &msg,const QDBusConnection &bus,const QVariant &replyVal,int delayMs,bool isError=false,bool recordCompleted=false) {
    const QString method=msg.member();
    ++inFlight;
    if(inFlight>maxInFlight) maxInFlight=inFlight;
    if(delayMs>0) {
      const quint64 gen=resetGen;
      QTimer::singleShot(delayMs,this,[this,gen,msg,bus,replyVal,isError,recordCompleted,method] {
        if(gen==resetGen && inFlight>0) --inFlight;
        bus.send(isError ? msg.createErrorReply(QDBusError::Failed,"Test read failure") : msg.createReply(replyVal));
        if(gen==resetGen && recordCompleted) completedReads[method]=completedReads.value(method).toInt()+1;
      });
    } else {
      --inFlight;
      bus.send(isError ? msg.createErrorReply(QDBusError::Failed,"Test read failure") : msg.createReply(replyVal));
      if(recordCompleted) completedReads[method]=completedReads.value(method).toInt()+1;
    }
  }
  bool deviceSupported=false;
  QString chargeType="Custom";
  QString customProfile,lastSavedProfile,chargingMode="stationary";
  QString customFanProfiles,builtinFanProfiles;
public:
  QString introspect(const QString &) const override {
    return "<interface name=\"com.uniwill.uccd\"><method name=\"GetWaterCoolerConnected\"><arg type=\"b\" direction=\"out\"/></method></interface>";
  }
  bool handleMessage(const QDBusMessage &msg,const QDBusConnection &bus) override {
    const auto method=msg.member(); QVariant result;
    if(method=="GetCpuTopologyJSON") {
      QJsonArray rows;for(int id=0;id<24;++id) rows.append(QJsonObject{{"id",id},{"online",id<8},{"hotpluggable",id!=0},{"type",id<8 ? "P" : "E"},{"physicalCore",id},{"siblings",QString::number(id)}});
      bus.send(msg.createReply(QString::fromUtf8(QJsonDocument(rows).toJson())));return true;
    }
    if(method=="TestCustomProfile") {customProfile=msg.arguments().value(0).toString();bus.send(msg.createReply(true));return true;}
    if(method=="TestCustomFanProfiles") {customFanProfiles=msg.arguments().value(0).toString();bus.send(msg.createReply(true));return true;}
    if(method=="GetCustomFanProfilesJSON" && !customFanProfiles.isEmpty()) {reads[method]=reads.value(method).toInt()+1;sendReadReply(msg,bus,customFanProfiles,effectiveReadDelay(method),false,true);return true;}
    if(method=="GetFanProfileNames" && !builtinFanProfiles.isEmpty()) {reads[method]=reads.value(method).toInt()+1;sendReadReply(msg,bus,builtinFanProfiles,effectiveReadDelay(method),false,true);return true;}
    if(method=="TestBuiltinFanProfiles") {builtinFanProfiles=msg.arguments().value(0).toString();bus.send(msg.createReply(true));return true;}
    if(method=="TestLastSavedProfile") {bus.send(msg.createReply(lastSavedProfile));return true;}
    if(method=="GetCustomProfilesJSON" && !customProfile.isEmpty()) {reads[method]=reads.value(method).toInt()+1;sendReadReply(msg,bus,QString("["+customProfile+"]"),effectiveReadDelay(method),false,true);return true;}
    if(method=="GetChargingProfilesAvailable") {bus.send(msg.createReply(QString("[\"stationary\",\"high_capacity\"]")));return true;}
    if(method=="GetCurrentChargingProfile") {bus.send(msg.createReply(chargingMode));return true;}
    if(method=="TestDriverHealth") {driverHealth=msg.arguments().value(0).toString();bus.send(msg.createReply(true));return true;}
    if(method=="GetDriverHealthJSON") {bus.send(msg.createReply(driverHealth.isEmpty() ? QString("{\"healthy\":true}") : driverHealth));return true;}
    if(method=="TestRuntimeProfile") {runtimeProfile=msg.arguments().value(0).toString();bus.send(msg.createReply(true));return true;}
    if(method=="TestFailControl") {failControl=msg.arguments().value(0).toBool();bus.send(msg.createReply(true));return true;}
    if(method=="TestLegacyLightbar") {legacyLightbar=msg.arguments().value(0).toBool();bus.send(msg.createReply(true));return true;}
    if(method=="TestLastLightbar") {bus.send(msg.createReply(lastLightbar));return true;}
    if(method=="TestLastPowerDevices") {bus.send(msg.createReply(lastDeviceSettings));return true;}
    if(method=="TestLastAppliedProfile") {bus.send(msg.createReply(lastAppliedProfile));return true;}
    if(method=="GetActiveProfileJSON" && !runtimeProfile.isEmpty()) {reads[method]=reads.value(method).toInt()+1;sendReadReply(msg,bus,runtimeProfile,effectiveReadDelay(method),false,true);return true;}
    if(visualFixture) if(auto reply=visualFixtureReply(method)){if(isProfileReadMethod(method)) reads[method]=reads.value(method).toInt()+1;sendReadReply(msg,bus,*reply,effectiveReadDelay(method),false,isProfileReadMethod(method));return true;}
    if (method=="TestEmitPowerPolicy") {
      auto signal=QDBusMessage::createSignal("/com/uniwill/uccd","com.uniwill.uccd","PowerPolicyChanged");
      signal.setArguments({msg.arguments().value(0)});bus.send(signal);result=true;
    }
    else if (method=="TestCoolerAuto") {coolerAuto=msg.arguments().value(0).toBool();result=true;}
    else if(method=="TestCoolerEnabled") {coolerEnabled=msg.arguments().value(0).toBool();result=true;}
    else if(method=="IsWaterCoolerEnabled") result=coolerEnabled;
    else if(method=="IsWaterCoolerAutoControlEnabled") result=coolerAuto;
    else if (method=="TestVisualFixture") {visualFixture=true;result=true;}
    else if (method=="TestChargeWindow") {chargeWindowTest=true;chargeStart=40;chargeEnd=80;chargeType="Custom";result=true;}
    else if (method=="TestCtgp") {ctgpTest=true;ctgpSupported=msg.arguments().value(0).toBool();ctgpAvailable=msg.arguments().value(1).toBool();ctgpDefault=msg.arguments().value(2).toInt();ctgpMax=msg.arguments().value(3).toInt();result=true;}
    else if (ctgpTest && method=="GetCTGPAdjustmentSupported") {reads[method]=reads.value(method).toInt()+1;result=ctgpSupported;}
    else if (ctgpTest && method=="GetNVIDIAPowerCTRLAvailable") {reads[method]=reads.value(method).toInt()+1;result=ctgpAvailable;}
    else if (ctgpTest && method=="GetNVIDIAPowerCTRLDefaultPowerLimit") {reads[method]=reads.value(method).toInt()+1;result=ctgpDefault;}
    else if (ctgpTest && method=="GetNVIDIAPowerCTRLMaxPowerLimit") {reads[method]=reads.value(method).toInt()+1;result=ctgpMax;}
    else if (chargeWindowTest && method=="GetChargeStartAvailableThresholds") {result=QString("[40,60]");}
    else if (chargeWindowTest && method=="GetChargeEndAvailableThresholds") {result=QString("[80,90,100]");}
    else if (chargeWindowTest && method=="GetChargeType") {result=chargeType;}
    else if (chargeWindowTest && method=="GetChargeStartThreshold") {result=chargeStart;}
    else if (chargeWindowTest && method=="GetChargeEndThreshold") {result=chargeEnd;}
    else if (method=="TestStats") result=QString::fromUtf8(QJsonDocument(QJsonObject{{"writes",writes},{"reads",reads},{"completedReads",completedReads},{"inFlight",inFlight},{"maxInFlight",maxInFlight},{"lastWaterCoolerLedMode",lastWaterCoolerLedMode},{"lastWaterCoolerLedColor",QJsonArray{lastWaterCoolerLedR,lastWaterCoolerLedG,lastWaterCoolerLedB}}}).toJson());
    else if (method=="TestReset") { customProfile.clear();customFanProfiles.clear();builtinFanProfiles.clear();lastSavedProfile.clear();chargingMode="stationary";writes={};reads={};completedReads={};runtimeProfile.clear();driverHealth.clear();lastAppliedProfile.clear();lastDeviceSettings.clear();lastLightbar.clear();failReads=false;failControl=false;legacyLightbar=false;visualFixture=false;coolerAuto=false;coolerEnabled=false;chargeWindowTest=false;ctgpTest=false;ctgpSupported=false;ctgpAvailable=false;ctgpDefault=0;ctgpMax=0;chargeStart=40;chargeEnd=80;applyDelayMs=0;readDelayMs=0;profileReadDelayMs=0;inFlight=0;maxInFlight=0;lastWaterCoolerLedR=-1;lastWaterCoolerLedG=-1;lastWaterCoolerLedB=-1;lastWaterCoolerLedMode=-1;++resetGen;deviceSupported=false;chargeType="Custom";result=true; }
    else if (method=="TestDelayApply") { applyDelayMs=msg.arguments().value(0).toInt();result=true; }
    else if (method=="TestDelayReads") { readDelayMs=msg.arguments().value(0).toInt();result=true; }
    else if (method=="TestDelayProfileReads") { profileReadDelayMs=msg.arguments().value(0).toInt();result=true; }
    else if (method=="TestDeviceSupported") { deviceSupported=msg.arguments().value(0).toBool();result=true; }
    else if (method=="TestFailReads") { failReads=msg.arguments().value(0).toBool();result=true; }
    else if ((method=="ApplyProfile" || method=="SetActiveProfile") && applyDelayMs>0) {
      const int delay=applyDelayMs;const bool fail=failControl;const quint64 gen=resetGen;const QString arg=msg.arguments().value(0).toString();
      QTimer::singleShot(delay,this,[this,msg,bus,fail,gen,method,arg] {
        if(fail || gen!=resetGen) {bus.send(msg.createReply(false));return;}
        writes.append(method);if(method=="ApplyProfile") lastAppliedProfile=arg;bus.send(msg.createReply(true));
      });
      return true;
    }
    else if (method=="TriggerLightbarNotification" && legacyLightbar) {bus.send(msg.createErrorReply(QDBusError::UnknownMethod,"Legacy daemon does not implement TriggerLightbarNotification"));return true;}
    else if (method=="TriggerLightbarAnimation" || method=="TriggerLightbarNotification" || method=="ScanPowerDevices" || method.startsWith("Register") || method.startsWith("Unregister") || method.startsWith("Set") || method.startsWith("TurnOff") || method=="EnableWaterCooler" || method.startsWith("Apply") || method.startsWith("Save") || method.startsWith("Delete") || method.startsWith("Revert")) {
      if(failControl) {bus.send(msg.createReply(false));return true;}
      if(method=="SaveCustomProfile") customProfile=lastSavedProfile=msg.arguments().value(0).toString();
      if(method=="SetChargingProfile") chargingMode=msg.arguments().value(0).toString();
      if(method=="SetLightbarSettingsJSON") lastLightbar=msg.arguments().value(0).toString();
      if(method=="SetPowerDeviceSettingsJSON") lastDeviceSettings=msg.arguments().value(0).toString();
      if(method=="SetWaterCoolerLEDColor") {lastWaterCoolerLedR=msg.arguments().value(0).toInt();lastWaterCoolerLedG=msg.arguments().value(1).toInt();lastWaterCoolerLedB=msg.arguments().value(2).toInt();lastWaterCoolerLedMode=msg.arguments().value(3).toInt();}
      writes.append(method);if(method=="ApplyProfile") lastAppliedProfile=msg.arguments().value(0).toString();bus.send(msg.createReply(true));return true;
    } else if (method=="IsDeviceSupported") result=deviceSupported;
    else if (method.endsWith("Supported") || method=="GetWebcamSWStatus" || method=="GetFnLockStatus" || method=="IsWaterCoolerEnabled") result=false;
    else if (method=="GetAvailableGovernors" || method=="GetAvailableEPPs") result=QString("[]");
    else if (method.startsWith("GetWaterCooler") || method=="GetMonitorDataSince") {
      reads[method]=reads.value(method).toInt()+1;
      if (method=="GetWaterCoolerConnected") result=true;
      else if (method=="GetWaterCoolerAvailable") result=false;
      else if (method=="GetWaterCoolerPumpLevel") result=3;
      else if (method=="GetWaterCoolerFanSpeed") result=100;
      else if (method=="GetMonitorDataSince") result=QByteArray();
      sendReadReply(msg,bus,result,readDelayMs>0 ? readDelayMs : 300,failReads,true);
      return true;
    } else if (method=="GetDisplayModesJSON") {
      result=QString(R"({"activeMode":{"refreshRates":[60,240]},"displayModes":[{"refreshRates":[60,240]}]})");
    } else if (method.endsWith("JSON") || (method.endsWith("Available") || method.endsWith("Thresholds")) || method=="GetFanProfileNames") {
      result=QString(method=="GetSettingsJSON" || method=="GetActiveProfileJSON" ? "{}" : "[]");
    } else if (method.startsWith("GetCurrent") || method=="GetPowerState") result=QString();
    else result=0;
    if(!method.startsWith("Test")) {sendReadReply(msg,bus,result,effectiveReadDelay(method));return true;}
    bus.send(msg.createReply(result));return true;
  }
};
