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
#include <QJsonDocument>
#include <QSet>
#include <QSignalBlocker>
#include <QWheelEvent>
#include <algorithm>
#include <utility>

namespace ucc {
namespace {
const QStringList &modeLabels() {
  static const QStringList labels = {QStringLiteral("AC"), QStringLiteral("Type-C"), QStringLiteral("Battery")};
  return labels;
}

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
  if(allowDefault) combo->addItem(QStringLiteral("Profile default"),QString());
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
  const QString type=entry[QStringLiteral("type")].toString().toLower();
  const QString lower=cleanDeviceName(entry[QStringLiteral("name")].toString()).toLower();
  if(lower.contains(QLatin1String("nvidia"))) return 0;
  if(type==QLatin1String("wifi") || lower.contains(QLatin1String("wi-fi")) || lower.contains(QLatin1String("wifi")) || lower.contains(QLatin1String("wireless"))) return 1;
  if(lower.contains(QLatin1String("audio")) || lower.contains(QLatin1String("sound")) || lower.contains(QLatin1String("hda"))) return 2;
  if(type==QLatin1String("usb") || lower.contains(QLatin1String("usb")) || lower.contains(QLatin1String("xhci"))) return 3;
  return 4;
}

bool isAdvancedPcieDevice(const QString &type,const QString &displayName) {
  if(type!=QLatin1String("pci")) return false;
  const QString lower=displayName.toLower();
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
  const auto &labels=modeLabels();
  for(int row=0;row<3;++row) {
    auto *modeLabel=new QLabel(labels[row],cpuGridHost);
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
  m_status=new QLabel;m_status->setObjectName("powerDevicesStatus");m_status->setTextFormat(Qt::PlainText);m_status->setWordWrap(true);layout->addWidget(m_status);

  setControlsEnabled(false);

  connect(m_search,&QLineEdit::textChanged,this,[this]{filter();});
  connect(m_showAdvancedPcie,&QCheckBox::toggled,this,[this]{filter();});
  connect(reloadButton,&QPushButton::clicked,this,&PowerDevicesTab::reloadAsync);
  connect(m_save,&QPushButton::clicked,this,&PowerDevicesTab::save);
  connect(m_scan,&QPushButton::clicked,this,&PowerDevicesTab::scan);
  if(m_client) {
    connect(m_client,&UccdClient::powerDeviceStatusChanged,this,&PowerDevicesTab::showStatus);
    connect(m_client,&UccdClient::connectionStatusChanged,this,[this](bool connected){
      m_op.reset();
      m_statusOp.reset();
      m_lastStatusObject=QJsonObject();
      m_hasLastStatus=false;
      if(connected) {
        reloadAsync();
      } else {
        m_available=false;
        setControlsEnabled(false);
        m_status->setText(QStringLiteral("Service unavailable"));
      }
    });
  }
  reloadAsync();
}

void PowerDevicesTab::setControlsEnabled(bool enabled) {
  const bool interactive=enabled && !readOnlyPreview && !m_op.busy && m_client && m_client->isConnected();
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
  if(!m_client || !m_client->isConnected()) {
    m_op.reset();
    m_statusOp.reset();
    m_lastStatusObject=QJsonObject();
    m_hasLastStatus=false;
    m_available=false;
    setControlsEnabled(false);
    m_status->setText(QStringLiteral("Service unavailable"));
    return;
  }
  if(m_op.busy) return;
  const auto gen=m_op.beginRead();
  const auto statusGen=m_statusOp.beginRead();
  readUccdBatch(this,{QStringLiteral("GetPowerDeviceSettingsJSON"),QStringLiteral("GetPowerDeviceStatusJSON")},
    [this,gen,statusGen](const QVariantMap &values){
      if(!m_op.isCurrentRead(gen)) return;
      const auto settingsIt=values.constFind(QStringLiteral("GetPowerDeviceSettingsJSON"));
      const auto document=(settingsIt!=values.constEnd())
        ? QJsonDocument::fromJson(settingsIt.value().toString().toUtf8())
        : QJsonDocument();
      applySettingsDocument(document);
      if(m_available) {
        if(m_statusOp.isCurrentRead(statusGen)) {
          if(const auto statusIt=values.constFind(QStringLiteral("GetPowerDeviceStatusJSON")); statusIt!=values.constEnd())
            applyStatusObject(QJsonDocument::fromJson(statusIt.value().toString().toUtf8()).object());
        } else if(m_hasLastStatus) {
          applyStatusObject(m_lastStatusObject);
        }
      }
    });
}

void PowerDevicesTab::applySettingsDocument(const QJsonDocument &document) {
  const bool available=document.isObject() && m_client && m_client->isConnected();
  m_available=available;
  if(!available) {
    setControlsEnabled(false);
    m_status->setText(QStringLiteral("Per-device controls require the updated UCC daemon."));
    return;
  }
  m_settings=document.object();
  m_enabled->setChecked(m_settings[QStringLiteral("enabled")].toBool(false));
  m_nvidia->setChecked(m_settings[QStringLiteral("keepNvidiaAwake")].toBool(false));
  const auto lid=m_settings[QStringLiteral("lid")].toObject();
  m_wakeOnlyLidKbd->setChecked(lid.value(QStringLiteral("wakeOnlyLidAndKeyboard")).toBool(true));

  static const QStringList kGovernors = {
    QStringLiteral("performance"), QStringLiteral("powersave"), QStringLiteral("ondemand"),
    QStringLiteral("conservative"), QStringLiteral("schedutil"), QStringLiteral("userspace")
  };
  static const QStringList kEpps = {
    QStringLiteral("performance"), QStringLiteral("balance_performance"),
    QStringLiteral("balance_power"), QStringLiteral("power"), QStringLiteral("default")
  };
  static const QStringList kAspms = {
    QStringLiteral("default"), QStringLiteral("performance"),
    QStringLiteral("powersave"), QStringLiteral("powersupersave")
  };

  const auto &modes=modeKeys();
  const auto cpu=m_settings[QStringLiteral("cpu")].toObject();
  for(int row=0;row<3;++row) {
    const auto policy=cpu[modes[row]].toObject();
    populateSelector(m_cpuCombos[static_cast<size_t>(row)][0],kGovernors,policy[QStringLiteral("governor")].toString(),true);
    populateSelector(m_cpuCombos[static_cast<size_t>(row)][1],kEpps,policy[QStringLiteral("epp")].toString(),true);
    populateSelector(m_cpuCombos[static_cast<size_t>(row)][2],kAspms,policy[QStringLiteral("aspm")].toString(),true);
  }

  QVector<std::pair<int, QJsonObject>> sortedEntries;
  const auto rawDevices=m_settings[QStringLiteral("devices")].toArray();
  sortedEntries.reserve(rawDevices.size());
  for(const auto &val:rawDevices) {
    QJsonObject obj=val.toObject();
    const int priority=devicePinPriority(obj);
    sortedEntries.push_back({priority, std::move(obj)});
  }
  std::stable_sort(sortedEntries.begin(),sortedEntries.end(),[](const auto &a,const auto &b){
    return a.first < b.first;
  });
  m_entries=QJsonArray();
  m_rowMeta.clear();
  m_rowMeta.reserve(sortedEntries.size());
  m_rowByPath.clear();
  m_rowByPath.reserve(sortedEntries.size());
  for(const auto &entry:sortedEntries) m_entries.append(entry.second);

  static const QStringList kPciUsbVals = {QStringLiteral("on"), QStringLiteral("auto")};
  static const QStringList kWifiVals = {QStringLiteral("off"), QStringLiteral("on")};
  static const QStringList kServiceVals = {QStringLiteral("active"), QStringLiteral("inactive")};
  static const QStringList kBinaryVals = {QStringLiteral("0"), QStringLiteral("1")};

  m_devices->setUpdatesEnabled(false);
  m_devices->setRowCount(0);
  const int entryCount=static_cast<int>(m_entries.size());
  m_devices->setRowCount(entryCount);
  for(int row=0;row<entryCount;++row) {
    m_devices->setRowHeight(row,38);
    const auto entry=m_entries[row].toObject();
    const auto type=entry[QStringLiteral("type")].toString();
    const auto path=entry[QStringLiteral("path")].toString();
    const auto displayName=cleanDeviceName(entry[QStringLiteral("name")].toString());
    m_rowMeta.push_back({displayName + QLatin1Char(' ') + path, isAdvancedPcieDevice(type,displayName)});
    m_rowByPath.insert(path,row);

    auto *label=new QTableWidgetItem(displayName);
    label->setToolTip((type.toUpper()+QStringLiteral(" · ")+path).toHtmlEscaped());
    m_devices->setItem(row,0,label);
    const bool isPciUsb=(type==QLatin1String("pci") || type==QLatin1String("usb"));
    const bool isWifi=(type==QLatin1String("wifi"));
    const bool isService=(type==QLatin1String("service"));
    const bool turbo=path.endsWith(QLatin1String("/no_turbo"));
    const bool watchdog=path.endsWith(QLatin1String("/nmi_watchdog"));
    const bool isDirtyWriteback=path.contains(QLatin1String("dirty_writeback"));
    const bool isPowerSave=path.contains(QLatin1String("power_save"));
    for(int column=1;column<=3;++column) {
      const auto value=entry[modes[column-1]+QStringLiteral("_val")].toString();
      const QStringList *values=nullptr;
      if(turbo || watchdog) values=&kBinaryVals;
      else if(isPciUsb) values=&kPciUsbVals;
      else if(isWifi) values=&kWifiVals;
      else if(isService) values=&kServiceVals;
      if(values) {
        auto *combo=selector(*values,value);
        if(isPciUsb) {combo->setItemText(0,QStringLiteral("Always on"));combo->setItemText(1,QStringLiteral("Power save (auto)"));}
        else if(isWifi) {combo->setItemText(0,QStringLiteral("Max performance"));combo->setItemText(1,QStringLiteral("Power save"));}
        else if(isService || turbo) {combo->setItemText(0,QStringLiteral("Enabled"));combo->setItemText(1,QStringLiteral("Disabled"));}
        else if(watchdog) {combo->setItemText(0,QStringLiteral("Disabled"));combo->setItemText(1,QStringLiteral("Enabled"));}
        combo->setSizeAdjustPolicy(QComboBox::AdjustToMinimumContentsLengthWithIcon);
        combo->setMinimumContentsLength(8);
        combo->setMinimumWidth(92);
        combo->setMaximumWidth(132);
        combo->setSizePolicy(QSizePolicy::Ignored,QSizePolicy::Fixed);
        m_devices->setCellWidget(row,column,combo);
      }
      else {
        auto *spin=new ValueSpin;spin->setRange(0,isDirtyWriteback ? 60000 : isPowerSave ? 3600 : 1);
        spin->setMinimumWidth(84);spin->setMaximumWidth(132);
        if(isDirtyWriteback) spin->setSuffix(QStringLiteral(" cs"));
        else if(isPowerSave) {spin->setSuffix(QStringLiteral(" s"));spin->setSpecialValueText(QStringLiteral("Off"));}
        spin->setValue(value.toInt());m_devices->setCellWidget(row,column,spin);
      }
    }
    m_devices->setItem(row,4,new QTableWidgetItem(QStringLiteral("—")));
  }
  setControlsEnabled(true);
  filter();
  m_devices->setUpdatesEnabled(true);
}

QJsonObject PowerDevicesTab::collect() const {
  auto result=m_settings;
  result[QStringLiteral("enabled")]=m_enabled->isChecked();
  result[QStringLiteral("keepNvidiaAwake")]=m_nvidia->isChecked();
  auto cpu=result[QStringLiteral("cpu")].toObject();
  static const QStringList kPolicyKeys={QStringLiteral("governor"),QStringLiteral("epp"),QStringLiteral("aspm")};
  const auto &modes=modeKeys();
  for(int row=0;row<3;++row) {
    auto policy=cpu[modes[row]].toObject();
    for(int col=0;col<3;++col) {
      if(auto *combo=m_cpuCombos[static_cast<size_t>(row)][static_cast<size_t>(col)])
        policy[kPolicyKeys[col]]=combo->currentData().toString();
    }
    cpu[modes[row]]=policy;
  }
  result[QStringLiteral("cpu")]=cpu;
  auto entries=m_entries;
  for(int row=0;row<static_cast<int>(entries.size());++row) {
    auto entry=entries[row].toObject();
    for(int column=1;column<=3;++column) {
      auto *widget=m_devices->cellWidget(row,column);
      if(auto *combo=qobject_cast<QComboBox *>(widget))
        entry[modes[column-1]+QStringLiteral("_val")]=combo->currentData().toString();
      else if(auto *spin=qobject_cast<QSpinBox *>(widget))
        entry[modes[column-1]+QStringLiteral("_val")]=QString::number(spin->value());
    }
    entries[row]=entry;
  }
  result[QStringLiteral("devices")]=entries;
  auto lid=result[QStringLiteral("lid")].toObject();
  lid[QStringLiteral("wakeOnlyLidAndKeyboard")]=m_wakeOnlyLidKbd->isChecked();
  result[QStringLiteral("lid")]=lid;
  return result;
}

void PowerDevicesTab::save() {
  if(readOnlyPreview || m_op.busy || !m_client || !m_client->isConnected()) return;
  const auto json=QJsonDocument(collect()).toJson(QJsonDocument::Compact).toStdString();
  const auto gen=m_op.begin();
  m_statusOp.invalidateReads();
  setControlsEnabled(false);
  m_status->setText(QStringLiteral("Saving power policies..."));
  m_client->setPowerDeviceSettingsJSONAsync(json,this,[this,gen](bool ok,const QString &errMsg) {
    if(!m_op.isCurrent(gen)) return;
    m_op.finish(gen);
    if(ok) {
      emit message(QStringLiteral("Power policies saved; applying to the current mode"));
      reloadAsync();
    } else {
      setControlsEnabled(m_available);
      const QString detail=errMsg.isEmpty()
        ? QStringLiteral("Power policies could not be saved; check values and daemon logs")
        : QStringLiteral("Power policies could not be saved: %1").arg(errMsg);
      emit message(detail);
      m_status->setText(errMsg.isEmpty() ? QStringLiteral("Failed to save power policies") : QStringLiteral("Failed to save power policies: %1").arg(errMsg));
    }
  });
}

void PowerDevicesTab::scan() {
  if(readOnlyPreview || m_op.busy || !m_client || !m_client->isConnected()) return;
  const auto gen=m_op.begin();
  m_statusOp.invalidateReads();
  setControlsEnabled(false);
  m_status->setText(QStringLiteral("Scanning hardware..."));
  m_client->scanPowerDevicesAsync(this,[this,gen](bool ok,const QString &errMsg) {
    if(!m_op.isCurrent(gen)) return;
    m_op.finish(gen);
    if(ok) {
      emit message(QStringLiteral("Hardware scan complete; existing per-mode settings preserved"));
      reloadAsync();
    } else {
      setControlsEnabled(m_available);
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
  const int rowCount=static_cast<int>(m_rowMeta.size());
  const bool wasEnabled=m_devices->updatesEnabled();
  if(wasEnabled) m_devices->setUpdatesEnabled(false);
  for(int row=0;row<rowCount;++row) {
    const auto &meta=m_rowMeta[row];
    const bool matchesQuery=query.isEmpty() || meta.searchKey.contains(query,Qt::CaseInsensitive);
    const bool hide=!matchesQuery || (!showAdvanced && meta.advancedPcie);
    if(m_devices->isRowHidden(row)!=hide)
      m_devices->setRowHidden(row,hide);
  }
  if(wasEnabled) m_devices->setUpdatesEnabled(true);
}

void PowerDevicesTab::showStatus(const QString &json) {
  if(m_op.busy || !m_available || !m_client || !m_client->isConnected()) return;
  m_statusOp.invalidateReads();
  const auto status=QJsonDocument::fromJson(json.toUtf8()).object();
  applyStatusObject(status);
}

void PowerDevicesTab::applyStatusObject(const QJsonObject &status) {
  m_lastStatusObject=status;
  m_hasLastStatus=true;
  if(status.isEmpty()) {
    const QString emptyText=QStringLiteral("No application results yet");
    if(m_status->text()!=emptyText) m_status->setText(emptyText);
    for(auto it=m_rowByPath.constBegin();it!=m_rowByPath.constEnd();++it) {
      if(auto *item=m_devices->item(it.value(),4)) {
        if(item->text()!=QStringLiteral("—")) item->setText(QStringLiteral("—"));
        if(const QString esc=it.key().toHtmlEscaped(); item->toolTip()!=esc) item->setToolTip(esc);
      }
    }
    return;
  }
  QString statusText=status[QStringLiteral("enabled")].toBool()
    ? QStringLiteral("Last applied mode: ")+status[QStringLiteral("mode")].toString()
    : QStringLiteral("Per-mode device policies are disabled");
  const auto cpu=status[QStringLiteral("cpu")].toObject();
  const QString governor=cpu[QStringLiteral("governor")].toString();
  if(!governor.isEmpty())
    statusText += QStringLiteral(" · CPU: ") + governor + QStringLiteral(" / ") + cpu[QStringLiteral("epp")].toString();
  if(status.contains(QStringLiteral("aspmApplied")) && !status[QStringLiteral("aspmApplied")].toBool())
    statusText += QStringLiteral(" · PCIe ASPM could not be applied");
  if(m_status->text()!=statusText)
    m_status->setText(statusText);

  QSet<QString> seenPaths;
  for(const auto &value:status[QStringLiteral("devices")].toArray()) {
    const auto result=value.toObject();
    const QString path=result[QStringLiteral("path")].toString();
    const auto it=m_rowByPath.constFind(path);
    if(it==m_rowByPath.constEnd()) continue;
    seenPaths.insert(path);
    auto *item=m_devices->item(it.value(),4);
    if(!item) continue;
    const QString text=result[QStringLiteral("ok")].toBool()
      ? QStringLiteral("Applied: ")+result[QStringLiteral("value")].toString()
      : QStringLiteral("Unavailable / failed");
    if(item->text()!=text) item->setText(text);
    const QString tip=result[QStringLiteral("guarded")].toBool()
      ? QStringLiteral("NVIDIA D0 workaround overrides auto")
      : path;
    if(const QString esc=tip.toHtmlEscaped(); item->toolTip()!=esc) item->setToolTip(esc);
  }
  for(auto it=m_rowByPath.constBegin();it!=m_rowByPath.constEnd();++it) {
    if(seenPaths.contains(it.key())) continue;
    if(auto *item=m_devices->item(it.value(),4)) {
      if(item->text()!=QStringLiteral("—")) item->setText(QStringLiteral("—"));
      if(const QString esc=it.key().toHtmlEscaped(); item->toolTip()!=esc) item->setToolTip(esc);
    }
  }
}
}
