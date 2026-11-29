// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include <QVariant>
#include <QDateTime>
#include <QJsonArray>
#include <QJsonObject>
#include <QJsonDocument>
#include <optional>
#include <cmath>

// Test-only demonstration data for rendering; never linked into ucc-gui.
inline std::optional<QVariant> visualFixtureReply(const QString &method) {
  const QString profiles=R"([{"id":"quiet","name":"Quiet","description":"Low noise"},{"id":"balanced","name":"Balanced","description":"Everyday work and browsing","fan":{"autoControlWC":false,"sameSpeed":true,"enableWaterCooler":true,"fanProfile":"balanced-cooling"},"odmPowerLimits":{"tdpValues":[65,90,110]}},{"id":"performance","name":"Performance","description":"Maximum performance"}])";
  const QString fan=R"({"id":"balanced-cooling","name":"Balanced cooling","tableCPU":[{"temp":30,"speed":0},{"temp":40,"speed":10},{"temp":50,"speed":25},{"temp":60,"speed":40},{"temp":70,"speed":55},{"temp":80,"speed":75},{"temp":90,"speed":90},{"temp":100,"speed":100}],"tableGPU":[{"temp":30,"speed":0},{"temp":40,"speed":10},{"temp":50,"speed":25},{"temp":60,"speed":40},{"temp":70,"speed":55},{"temp":80,"speed":75},{"temp":90,"speed":90},{"temp":100,"speed":100}]})";
  if(method=="GetSystemInfoJSON") return QString(R"({"laptopModel":"MECHREVO YAOSHI Series-X6AR55xY","cpuModel":"Intel Core Ultra 9 275HX","dGpuModel":"NVIDIA GeForce RTX 5080 Laptop GPU"})");
  if(method=="GetLightbarSettingsJSON") return QString(R"JSON({"managed":true,"silent_mode":false,"welcome_anim":false,"power_settings":{"ac":{"enabled":true,"brightness_val":0,"mode":"Flash (stays off)","color_mode":[43,47,255]},"type_c":{"enabled":true,"brightness_val":148,"mode":"Flash (stays off)","color_mode":"Auto"},"bat":{"enabled":false,"brightness_val":50,"mode":"Flash (stays off)","color_mode":"Auto"}}})JSON");
  if(method=="GetLightbarStatusJSON") return QString(R"({"available":true,"managed":true,"mode":"type_c","animating":false,"zones":8,"maxBrightness":50,"ok":true})");
  if(method=="GetPowerPolicyJSON") return QString(R"({"real_power_source":"type_c","current_mode":"type_c","manual_mode":"auto","profile_state":"power_type_c"})");
  if(method=="GetPowerDeviceSettingsJSON") return QString(R"({"enabled":true,"keepNvidiaAwake":true,"lid":{"ac":"screen_off","type_c":"screen_off","bat":"suspend","wakeOnlyLidAndKeyboard":true,"turnOffKeyboardBacklightOnLidClose":true,"turnOffWaterCoolerLedOnLidClose":false},"cpu":{"ac":{"governor":"performance","epp":"performance","aspm":"default"},"type_c":{"governor":"powersave","epp":"balance_performance","aspm":"default"},"bat":{"governor":"powersave","epp":"power","aspm":"powersupersave"}},"devices":[{"type":"pci","name":"NVIDIA GeForce RTX 5080 runtime PM","path":"/sys/bus/pci/devices/0000:02:00.0/power/control","ac_val":"on","type_c_val":"auto","bat_val":"auto"},{"type":"wifi","name":"Wi-Fi power save","path":"wlan0","ac_val":"off","type_c_val":"on","bat_val":"on"},{"type":"sys","name":"CPU Turbo Boost","path":"/sys/devices/system/cpu/intel_pstate/no_turbo","ac_val":"0","type_c_val":"0","bat_val":"1"},{"type":"sys","name":"VM Writeback","path":"/proc/sys/vm/dirty_writeback_centisecs","ac_val":"500","type_c_val":"1500","bat_val":"1500"}]})");
  if(method=="GetPowerDeviceStatusJSON") return QString(R"({"mode":"bat","enabled":true,"devices":[{"path":"/sys/bus/pci/devices/0000:02:00.0/power/control","value":"on","ok":true,"guarded":true}]})");
  if(method=="GetDefaultProfilesJSON") return profiles;
  if(method=="GetActiveProfileJSON") return QString(R"({"id":"balanced","name":"Balanced"})");
  if(method=="GetPowerState") return QString("mains");
  if(method=="GetWaterCoolerSupported" || method=="GetKeyboardBacklightControlSupported" || method=="GetWaterCoolerConnected" || method=="GetWebcamSWStatus" || method=="IsWaterCoolerEnabled") return true;
  if(method=="GetKeyboardBacklightCapabilitiesJSON") return QString(R"({"zones":128,"maxBrightness":255,"maxRed":255,"maxGreen":255,"maxBlue":255})");
  if(method=="GetKeyboardBacklightStatesJSON") {
    QJsonArray keys;for(int i=0;i<128;++i) keys.append(QJsonObject{{"mode",0},{"brightness",128},{"red",239},{"green",0},{"blue",216}});
    return QString::fromUtf8(QJsonDocument(keys).toJson(QJsonDocument::Compact));
  }
  if(method=="GetCustomKeyboardProfilesJSON") return QString(R"([{"id":"keyboard","name":"Keyboard","brightness":128}])");
  if(method=="GetFanProfileNames") return QString(R"([{"id":"balanced-cooling","name":"Balanced cooling"}])");
  if(method=="GetFanProfile") return fan;
  if(method=="ODMPowerLimitsJSON") return QString("[110,110,110]");
  if(method=="GetCpuCoreCount") return 24;
  if(method=="GetAvailableGovernors") return QString(R"(["powersave","performance"])");
  if(method=="GetAvailableEPPs") return QString(R"(["balance_performance","balance_power","performance"])");
  if(method=="GetCpuFrequencyMHz") return 1700;
  if(method=="GetDisplayBrightness") return 75;
  if(method=="GetCpuPowerValuesJSON") return QString(R"({"powerDraw":38.4})");
  if(method=="GetDGpuInfoValuesJSON") return QString(R"({"temp":51,"coreFrequency":1900,"powerDraw":73.5,"computeUtilPct":8,"memoryUtilPct":4,"currentPstate":4,"grClockOffsetMHz":0,"memClockOffsetMHz":0})");
  if(method.startsWith("GetFanData")) return QVariantMap{{"temp",QVariantMap{{"timestamp",QDateTime::currentMSecsSinceEpoch()},{"data",52}}},{"speed",QVariantMap{{"timestamp",QDateTime::currentMSecsSinceEpoch()},{"data",31}}}};
  if(method=="GetMonitorDataSince") {
    QByteArray packet;const double values[]={52,31,38.4,3200,51,31,73.5,1900,4100,900};
    const auto now=QDateTime::currentMSecsSinceEpoch();
    for(quint8 id=0;id<10;++id) {
      const quint32 count=120;packet.append(reinterpret_cast<const char*>(&id),sizeof(id));packet.append(reinterpret_cast<const char*>(&count),sizeof(count));
      for(quint32 i=0;i<count;++i){const qint64 ts=now-300000+i*2500;double val=values[id]+std::sin(i*0.3+id)*((id==3)?900:(id==7)?180:2);packet.append(reinterpret_cast<const char*>(&ts),sizeof(ts));packet.append(reinterpret_cast<const char*>(&val),sizeof(val));}
    }
    return packet;
  }
  return std::nullopt;
}
