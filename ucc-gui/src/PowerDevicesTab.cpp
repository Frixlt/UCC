// SPDX-License-Identifier: GPL-3.0-or-later
#include "PowerDevicesTab.hpp"
#include "AsyncRead.hpp"
#include "FluentTheme.hpp"
#include "PreviewMode.hpp"
#include <QVBoxLayout>
#include <QHBoxLayout>
#include <QGridLayout>
#include <QHeaderView>
#include <QScrollArea>
#include <QSpinBox>
#include <QComboBox>
#include <QJsonDocument>
#include <QSignalBlocker>
#include <QVector>
#include <QWheelEvent>
#include <algorithm>

namespace ucc {
namespace {
const QStringList modes={"ac","type_c","bat"};
const QStringList modeLabels={"AC","Type-C","Battery"};

class ValueSpin : public QSpinBox {
public:
  using QSpinBox::QSpinBox;
protected:
  void wheelEvent(QWheelEvent *event) override {event->ignore();}
};

class ValueSelector : public QComboBox {
public:
  using QComboBox::QComboBox;
protected:
  void wheelEvent(QWheelEvent *event) override {event->ignore();}
};

void populateSelector(QComboBox *combo,const QStringList &values,const QString &selected,bool allowDefault=false) {
  const QSignalBlocker blocked(combo);
  combo->clear();
  if(allowDefault) combo->addItem("Profile default",QString());
  for(const auto &value:values) combo->addItem(value,value);
  int index=combo->findData(selected);
  if(index<0 && !selected.isEmpty()) {combo->addItem(selected,selected);index=combo->count()-1;}
  combo->setCurrentIndex(qMax(0,index));
}

QComboBox *selector(const QStringList &values,const QString &selected,bool allowDefault=false) {
  auto *combo=new ValueSelector;
  populateSelector(combo,values,selected,allowDefault);
  return combo;
}

QString cleanDeviceName(QString name) {
  name.remove(QLatin1Char('"'));
  return name.simplified();
}

int devicePinPriority(const QJsonObject &entry) {
  const QString type=entry["type"].toString().toLower();
  const QString lower=cleanDeviceName(entry["name"].toString()).toLower();
  if(lower.contains(QLatin1String("nvidia"))) return 0;
  if(type==QLatin1String("wifi") || lower.contains(QLatin1String("wi-fi")) || lower.contains(QLatin1String("wifi")) || lower.contains(QLatin1String("wireless"))) return 1;
  if(lower.contains(QLatin1String("audio")) || lower.contains(QLatin1String("sound")) || lower.contains(QLatin1String("hda"))) return 2;
  if(type==QLatin1String("usb") || lower.contains(QLatin1String("usb")) || lower.contains(QLatin1String("xhci"))) return 3;
  return 4;
}

bool isAdvancedPcieDevice(const QJsonObject &entry) {
  if(entry["type"].toString()!=QLatin1String("pci")) return false;
  const QString lower=cleanDeviceName(entry["name"].toString()).toLower();
  return lower.contains(QLatin1String("root port")) ||
         lower.contains(QLatin1String("bridge"));
}

void tableStyle(QTableWidget *table) {
  table->verticalHeader()->hide();
  table->verticalHeader()->setDefaultSectionSize(38);
  table->setShowGrid(false);
  table->setAlternatingRowColors(true);
  table->setSelectionMode(QAbstractItemView::NoSelection);
  table->setEditTriggers(QAbstractItemView::NoEditTriggers);
  table->setWordWrap(false);
}
}

PowerDevicesTab::PowerDevicesTab(UccdClient *client,QWidget *parent) : QWidget(parent),m_client(client) {
  auto *outer=new QVBoxLayout(this);outer->setContentsMargins(0,0,0,0);
  auto *scroll=new QScrollArea(this);scroll->setWidgetResizable(true);scroll->setFrameShape(QFrame::NoFrame);
  outer->addWidget(scroll);
  auto *body=new QWidget;scroll->setWidget(body);
  auto *layout=new QVBoxLayout(body);layout->setContentsMargins(0,0,0,0);layout->setSpacing(12);
  auto *description=new QLabel("Choose each device's behavior on AC, USB-C power and battery. These policies follow the effective power mode, including manual overrides.");
  description->setWordWrap(true);description->setObjectName("muted");layout->addWidget(description);
  m_enabled=new QCheckBox("Enable per-mode CPU and device policies");m_enabled->setObjectName("powerDevicesEnabled");
  m_enabled->setEnabled(!readOnlyPreview);layout->addWidget(m_enabled);

  auto *cpuCard=FluentTheme::createCard();
  auto *cpuLayout=new QVBoxLayout(cpuCard);
  cpuLayout->setContentsMargins(16,14,16,14);
  cpuLayout->setSpacing(10);
  auto *title=new QLabel("CPU and PCIe power policy");title->setObjectName("cardTitle");cpuLayout->addWidget(title);

  auto *cpuGridHost=new QWidget(cpuCard);
  cpuGridHost->setObjectName("cpuPowerPolicyGrid");
  auto *cpuGrid=new QGridLayout(cpuGridHost);
  cpuGrid->setContentsMargins(0,0,0,0);
  cpuGrid->setHorizontalSpacing(12);
  cpuGrid->setVerticalSpacing(8);

  const QStringList headers={"Mode","Governor","Energy preference","PCIe ASPM"};
  for(int col=0;col<headers.size();++col) {
    auto *hdr=new QLabel(headers[col],cpuGridHost);
    hdr->setObjectName("subheading");
    cpuGrid->addWidget(hdr,0,col);
  }
  for(int row=0;row<3;++row) {
    auto *modeLabel=new QLabel(modeLabels[row],cpuGridHost);
    modeLabel->setMinimumWidth(56);
    cpuGrid->addWidget(modeLabel,row+1,0);
    for(int col=0;col<3;++col) {
      auto *combo=new ValueSelector(cpuGridHost);
      combo->setSizeAdjustPolicy(QComboBox::AdjustToMinimumContentsLengthWithIcon);
      combo->setMinimumContentsLength(6);
      combo->setMinimumWidth(96);
      combo->setSizePolicy(QSizePolicy::Ignored,QSizePolicy::Fixed);
      combo->setEnabled(!readOnlyPreview);
      m_cpuCombos[static_cast<size_t>(row)][static_cast<size_t>(col)]=combo;
      cpuGrid->addWidget(combo,row+1,col+1);
    }
  }
  cpuGrid->setColumnStretch(0,0);
  for(int col=1;col<=3;++col) cpuGrid->setColumnStretch(col,1);
  cpuLayout->addWidget(cpuGridHost);
  layout->addWidget(cpuCard);

  m_nvidia=new QCheckBox("Keep NVIDIA awake (Blackwell workaround)");m_nvidia->setObjectName("keepNvidiaAwake");
  m_nvidia->setToolTip("Keeps NVIDIA awake in every power mode and enables persistence. Uncheck and Save and apply to restore the per-mode policy; auto also disables persistence.");
  m_nvidia->setEnabled(!readOnlyPreview);layout->addWidget(m_nvidia);

  auto *lidCard=FluentTheme::createCard();
  auto *lidLayout=new QVBoxLayout(lidCard);
  lidLayout->setContentsMargins(16,12,16,12);
  lidLayout->setSpacing(8);
  auto *lidTitle=new QLabel("Sleep wakeup");lidTitle->setObjectName("cardTitle");lidLayout->addWidget(lidTitle);
  m_wakeOnlyLidKbd=new QCheckBox("Wake from sleep only by opening lid or pressing built-in keyboard");
  m_wakeOnlyLidKbd->setObjectName("wakeOnlyLidAndKeyboard");
  m_wakeOnlyLidKbd->setToolTip("Disables wakeups from mouse, USB receivers, AC/USB-C power, RTC timers, and Thunderbolt devices.");
  m_wakeOnlyLidKbd->setEnabled(!readOnlyPreview);
  lidLayout->addWidget(m_wakeOnlyLidKbd);
  layout->addWidget(lidCard);

  auto *toolbar=new QHBoxLayout;
  toolbar->setSpacing(8);
  m_search=new QLineEdit;m_search->setPlaceholderText("Filter devices by name or path");m_search->setMinimumWidth(100);m_search->setSizePolicy(QSizePolicy::Expanding,QSizePolicy::Fixed);toolbar->addWidget(m_search,1);
  auto *reloadButton=new QPushButton("Reload");toolbar->addWidget(reloadButton);
  m_scan=new QPushButton("Re-scan hardware");m_scan->setObjectName("scanPowerDevices");toolbar->addWidget(m_scan);
  m_save=new QPushButton("Save and apply");m_save->setObjectName("savePowerDevices");m_save->setProperty("primary",true);toolbar->addWidget(m_save);
  layout->addLayout(toolbar);
  m_showAdvancedPcie=new QCheckBox("Show advanced PCIe devices");
  m_showAdvancedPcie->setObjectName("showAdvancedPcieDevices");
  m_showAdvancedPcie->setChecked(false);
  layout->addWidget(m_showAdvancedPcie);

  m_devices=new QTableWidget(0,5);m_devices->setObjectName("powerDeviceTable");
  m_devices->setHorizontalHeaderLabels({"Device","AC","Type-C","Battery","Last application"});tableStyle(m_devices);
  m_devices->setMinimumHeight(220);
  m_devices->setTextElideMode(Qt::ElideRight);
  m_devices->horizontalHeader()->setMinimumSectionSize(72);
  m_devices->horizontalHeader()->setSectionResizeMode(0,QHeaderView::Stretch);
  for(int column=1;column<5;++column) m_devices->horizontalHeader()->setSectionResizeMode(column,QHeaderView::ResizeToContents);
  layout->addWidget(m_devices,1);
  m_status=new QLabel;m_status->setObjectName("powerDevicesStatus");m_status->setWordWrap(true);layout->addWidget(m_status);

  setControlsEnabled(false);

  connect(m_search,&QLineEdit::textChanged,this,[this]{filter();});
  connect(m_showAdvancedPcie,&QCheckBox::toggled,this,[this]{filter();});
  connect(reloadButton,&QPushButton::clicked,this,&PowerDevicesTab::reloadAsync);
  connect(m_save,&QPushButton::clicked,this,&PowerDevicesTab::save);
  connect(m_scan,&QPushButton::clicked,this,&PowerDevicesTab::scan);
  if(m_client) {
    connect(m_client,&UccdClient::powerDeviceStatusChanged,this,&PowerDevicesTab::showStatus);
    connect(m_client,&UccdClient::connectionStatusChanged,this,[this](bool connected){
      if(connected) {
        m_busy=false;
        reloadAsync();
      } else {
        ++m_generation;
        m_busy=false;
        m_available=false;
        setControlsEnabled(false);
        m_status->setText("Service unavailable");
      }
    });
  }
  reloadAsync();
}

void PowerDevicesTab::setControlsEnabled(bool enabled) {
  const bool interactive=enabled && !readOnlyPreview && !m_busy && m_client && m_client->isConnected();
  if(m_enabled) m_enabled->setEnabled(interactive);
  if(m_nvidia) m_nvidia->setEnabled(interactive);
  if(m_wakeOnlyLidKbd) m_wakeOnlyLidKbd->setEnabled(interactive);
  if(m_save) m_save->setEnabled(interactive);
  if(m_scan) m_scan->setEnabled(interactive);
  for(int row=0;row<3;++row) {
    for(int col=0;col<3;++col) {
      if(auto *combo=m_cpuCombos[static_cast<size_t>(row)][static_cast<size_t>(col)])
        combo->setEnabled(interactive);
    }
  }
  if(m_devices) {
    for(int row=0;row<m_devices->rowCount();++row) {
      for(int col=1;col<=3;++col) {
        if(auto *widget=m_devices->cellWidget(row,col))
          widget->setEnabled(interactive);
      }
    }
  }
}

void PowerDevicesTab::reload() {
  reloadAsync();
}

void PowerDevicesTab::reloadAsync() {
  if(!m_client) {
    m_available=false;
    setControlsEnabled(false);
    m_status->setText("Service unavailable");
    return;
  }
  if(m_busy) return;
  const auto gen=++m_generation;
  readUccdBatch(this,{QStringLiteral("GetPowerDeviceSettingsJSON"),QStringLiteral("GetPowerDeviceStatusJSON")},
    [this,gen](const QVariantMap &values){
      if(gen!=m_generation) return;
      const auto document=values.contains(QStringLiteral("GetPowerDeviceSettingsJSON"))
        ? QJsonDocument::fromJson(values.value(QStringLiteral("GetPowerDeviceSettingsJSON")).toString().toUtf8())
        : QJsonDocument();
      applySettingsDocument(document);
      if(document.isObject() && values.contains(QStringLiteral("GetPowerDeviceStatusJSON")))
        showStatus(values.value(QStringLiteral("GetPowerDeviceStatusJSON")).toString());
    });
}

void PowerDevicesTab::applySettingsDocument(const QJsonDocument &document) {
  const bool available=document.isObject() && m_client && m_client->isConnected();
  m_available=available;
  if(!available) {
    setControlsEnabled(false);
    m_status->setText("Per-device controls require the updated UCC daemon.");
    return;
  }
  m_settings=document.object();m_enabled->setChecked(m_settings["enabled"].toBool(false));
  m_nvidia->setChecked(m_settings["keepNvidiaAwake"].toBool(false));
  const auto lid=m_settings["lid"].toObject();
  m_wakeOnlyLidKbd->setChecked(lid.value("wakeOnlyLidAndKeyboard").toBool(true));

  const auto cpu=m_settings["cpu"].toObject();
  for(int row=0;row<3;++row) {
    const auto policy=cpu[modes[row]].toObject();
    populateSelector(m_cpuCombos[static_cast<size_t>(row)][0],{"performance","powersave","ondemand","conservative","schedutil","userspace"},policy["governor"].toString(),true);
    populateSelector(m_cpuCombos[static_cast<size_t>(row)][1],{"performance","balance_performance","balance_power","power","default"},policy["epp"].toString(),true);
    populateSelector(m_cpuCombos[static_cast<size_t>(row)][2],{"default","performance","powersave","powersupersave"},policy["aspm"].toString(),true);
  }

  QVector<QJsonObject> sortedEntries;
  const auto rawDevices=m_settings["devices"].toArray();
  sortedEntries.reserve(rawDevices.size());
  for(const auto &val:rawDevices) sortedEntries.push_back(val.toObject());
  std::stable_sort(sortedEntries.begin(),sortedEntries.end(),[](const QJsonObject &a,const QJsonObject &b){
    return devicePinPriority(a) < devicePinPriority(b);
  });
  m_entries=QJsonArray();
  for(const auto &obj:sortedEntries) m_entries.append(obj);

  m_devices->setRowCount(0);m_devices->setRowCount(static_cast<int>(m_entries.size()));
  for(int row=0;row<m_entries.size();++row) {
    m_devices->setRowHeight(row,38);
    const auto entry=m_entries[row].toObject();const auto type=entry["type"].toString(),path=entry["path"].toString();
    auto *label=new QTableWidgetItem(cleanDeviceName(entry["name"].toString()));
    label->setToolTip(type.toUpper()+" · "+path);
    m_devices->setItem(row,0,label);
    for(int column=1;column<=3;++column) {
      const auto value=entry[modes[column-1]+"_val"].toString();
      QStringList values;
      if(type=="pci" || type=="usb") values={"on","auto"};
      else if(type=="wifi") values={"off","on"};
      else if(type=="service") values={"active","inactive"};
      const bool turbo=path.endsWith("/no_turbo"), watchdog=path.endsWith("/nmi_watchdog");
      if(turbo || watchdog) values={"0","1"};
      if(!values.isEmpty()) {
        auto *combo=selector(values,value);
        if(type=="pci" || type=="usb") {combo->setItemText(0,"Always on");combo->setItemText(1,"Power save (auto)");}
        else if(type=="wifi") {combo->setItemText(0,"Max performance");combo->setItemText(1,"Power save");}
        else if(type=="service") {combo->setItemText(0,"Enabled");combo->setItemText(1,"Disabled");}
        else if(turbo) {combo->setItemText(0,"Enabled");combo->setItemText(1,"Disabled");}
        else if(watchdog) {combo->setItemText(0,"Disabled");combo->setItemText(1,"Enabled");}
        combo->setSizeAdjustPolicy(QComboBox::AdjustToMinimumContentsLengthWithIcon);
        combo->setMinimumContentsLength(8);
        combo->setMinimumWidth(92);
        combo->setMaximumWidth(132);
        combo->setSizePolicy(QSizePolicy::Ignored,QSizePolicy::Fixed);
        m_devices->setCellWidget(row,column,combo);
      }
      else {
        auto *spin=new ValueSpin;spin->setRange(0,path.contains("dirty_writeback") ? 60000 : path.contains("power_save") ? 3600 : 1);
        spin->setMinimumWidth(84);spin->setMaximumWidth(132);
        if(path.contains("dirty_writeback")) spin->setSuffix(" cs");
        else if(path.contains("power_save")) {spin->setSuffix(" s");spin->setSpecialValueText("Off");}
        spin->setValue(value.toInt());m_devices->setCellWidget(row,column,spin);
      }
    }
    m_devices->setItem(row,4,new QTableWidgetItem("—"));
  }
  setControlsEnabled(true);
  filter();
}

QJsonObject PowerDevicesTab::collect() const {
  auto result=m_settings;result["enabled"]=m_enabled->isChecked();result["keepNvidiaAwake"]=m_nvidia->isChecked();
  auto cpu=result["cpu"].toObject();
  const QStringList policyKeys={"governor","epp","aspm"};
  for(int row=0;row<3;++row) {
    auto policy=cpu[modes[row]].toObject();
    for(int col=0;col<3;++col) {
      if(auto *combo=m_cpuCombos[static_cast<size_t>(row)][static_cast<size_t>(col)])
        policy[policyKeys[col]]=combo->currentData().toString();
    }
    cpu[modes[row]]=policy;
  }
  result["cpu"]=cpu;auto entries=m_entries;
  for(int row=0;row<entries.size();++row) {
    auto entry=entries[row].toObject();
    for(int column=1;column<=3;++column) {
      auto *widget=m_devices->cellWidget(row,column);
      if(auto *combo=qobject_cast<QComboBox *>(widget))
        entry[modes[column-1]+"_val"]=combo->currentData().toString();
      else if(auto *spin=qobject_cast<QSpinBox *>(widget))
        entry[modes[column-1]+"_val"]=QString::number(spin->value());
    }
    entries[row]=entry;
  }
  result["devices"]=entries;
  auto lid=result["lid"].toObject();
  lid["wakeOnlyLidAndKeyboard"]=m_wakeOnlyLidKbd->isChecked();
  result["lid"]=lid;
  return result;
}

void PowerDevicesTab::save() {
  if(readOnlyPreview || m_busy || !m_client || !m_client->isConnected()) return;
  const auto json=QJsonDocument(collect()).toJson(QJsonDocument::Compact).toStdString();
  m_busy=true;
  const auto gen=++m_generation;
  setControlsEnabled(false);
  m_status->setText("Saving power policies...");
  m_client->setPowerDeviceSettingsJSONAsync(json,this,[this,gen](bool ok,const QString &errMsg) {
    if(gen!=m_generation) return;
    m_busy=false;
    setControlsEnabled(m_available);
    if(ok) {
      emit message("Power policies saved; applying to the current mode");
      reloadAsync();
    } else {
      const QString detail=errMsg.isEmpty()
        ? QStringLiteral("Power policies could not be saved; check values and daemon logs")
        : QStringLiteral("Power policies could not be saved: %1").arg(errMsg);
      emit message(detail);
      m_status->setText(errMsg.isEmpty() ? QStringLiteral("Failed to save power policies") : QStringLiteral("Failed to save power policies: %1").arg(errMsg));
    }
  });
}

void PowerDevicesTab::scan() {
  if(readOnlyPreview || m_busy || !m_client || !m_client->isConnected()) return;
  m_busy=true;
  const auto gen=++m_generation;
  setControlsEnabled(false);
  m_status->setText("Scanning hardware...");
  m_client->scanPowerDevicesAsync(this,[this,gen](bool ok,const QString &errMsg) {
    if(gen!=m_generation) return;
    m_busy=false;
    setControlsEnabled(m_available);
    if(ok) {
      emit message("Hardware scan complete; existing per-mode settings preserved");
      reloadAsync();
    } else {
      const QString detail=errMsg.isEmpty()
        ? QStringLiteral("Hardware scan failed")
        : QStringLiteral("Hardware scan failed: %1").arg(errMsg);
      emit message(detail);
      m_status->setText(detail);
    }
  });
}

void PowerDevicesTab::filter() {
  const auto query=m_search->text();
  const bool showAdvanced=m_showAdvancedPcie && m_showAdvancedPcie->isChecked();
  for(int row=0;row<m_entries.size();++row) {
    const auto entry=m_entries[row].toObject();
    const QString displayName=cleanDeviceName(entry["name"].toString());
    const bool matchesQuery=(displayName+" "+entry["path"].toString()).contains(query,Qt::CaseInsensitive);
    const bool hiddenAdvanced=!showAdvanced && isAdvancedPcieDevice(entry);
    m_devices->setRowHidden(row,!matchesQuery || hiddenAdvanced);
  }
}

void PowerDevicesTab::showStatus(const QString &json) {
  const auto status=QJsonDocument::fromJson(json.toUtf8()).object();
  if(status.isEmpty()) {m_status->setText("No application results yet");return;}
  m_status->setText(status["enabled"].toBool() ? "Last applied mode: "+status["mode"].toString() : "Per-mode device policies are disabled");
  const auto cpu=status["cpu"].toObject();
  if(!cpu["governor"].toString().isEmpty()) m_status->setText(m_status->text()+" · CPU: "+cpu["governor"].toString()+" / "+cpu["epp"].toString());
  if(status.contains("aspmApplied") && !status["aspmApplied"].toBool()) m_status->setText(m_status->text()+" · PCIe ASPM could not be applied");
  for(const auto &value:status["devices"].toArray()) {
    const auto result=value.toObject();
    for(int row=0;row<m_entries.size();++row) if(m_entries[row].toObject()["path"]==result["path"]) {
      auto *item=m_devices->item(row,4);if(!item) continue;
      item->setText(result["ok"].toBool() ? "Applied: "+result["value"].toString() : "Unavailable / failed");
      item->setToolTip(result["guarded"].toBool() ? "NVIDIA D0 workaround overrides auto" : result["path"].toString());
    }
  }
}
}
