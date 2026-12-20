// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include "UccdClient.hpp"
#include "AsyncOpSlot.hpp"
#include "AsyncRead.hpp"
#include "PreviewMode.hpp"
#include "FluentTheme.hpp"
#include <QWidget>
#include <QFormLayout>
#include <QVBoxLayout>
#include <QComboBox>
#include <QPushButton>
#include <QLabel>
#include <QPointer>
#include <QJsonDocument>
#include <QJsonArray>

namespace ucc {
class BatterySettingsWidget : public QWidget {
public:
  explicit BatterySettingsWidget(UccdClient* client,QWidget* parent=nullptr):QWidget(parent),m_client(client) {
    setObjectName("batterySettings");
    auto* layout=new QVBoxLayout(this);layout->setContentsMargins(0,8,0,8);
    auto* card=FluentTheme::createCard();layout->addWidget(card);
    auto* form=new QFormLayout(card);
    auto* title=new QLabel("Battery charging");title->setObjectName("sectionTitle");form->addRow(title);
    auto* hint=new QLabel("These settings apply to the laptop and stay the same when performance profiles change.");hint->setWordWrap(true);hint->setObjectName("muted");form->addRow(hint);
    m_mode=new QComboBox;m_mode->setObjectName("globalChargingProfile");
    m_priority=new QComboBox;m_priority->setObjectName("globalChargingPriority");
    m_limit=new QComboBox;m_limit->setObjectName("globalChargeLimit");
    for(auto* combo:{m_mode,m_priority,m_limit}) {combo->setSizeAdjustPolicy(QComboBox::AdjustToMinimumContentsLengthWithIcon);combo->setMinimumContentsLength(10);}
    m_limit->addItem("Full capacity (100%)","full");m_limit->addItem("Reduced (60–90%)","reduced");m_limit->addItem("Stationary (40–80%)","stationary");
    form->addRow("Charging mode",m_mode);form->addRow("USB-C priority",m_priority);form->addRow("Charge limit",m_limit);
    m_apply=new QPushButton("Save and apply");m_apply->setObjectName("saveBatterySettings");m_apply->setProperty("primary",true);m_apply->setEnabled(false);
    form->addRow(m_apply);m_status=new QLabel("Loading charging settings…");m_status->setTextFormat(Qt::PlainText);m_status->setWordWrap(true);form->addRow(m_status);
    m_form=form;
    connect(m_apply,&QPushButton::clicked,this,[this]{apply();});
    if(m_client) connect(m_client,&UccdClient::connectionStatusChanged,this,[this](bool connected){m_op.reset();if(connected) reload();else {setControlsEnabled(false);setStatusText(QStringLiteral("Service unavailable"));}});
    reload();
  }
  void reload(const QString& statusOverride={}) {
    if(m_op.busy) return;
    setControlsEnabled(false);
    if(!m_client || !m_client->isConnected()) {
      m_op.reset();
      setStatusText(statusOverride.isEmpty() ? QStringLiteral("Service unavailable") : statusOverride);
      return;
    }
    const auto gen=m_op.beginRead();
    readUccdBatch(this,{
      QStringLiteral("GetChargingProfilesAvailable"),QStringLiteral("GetCurrentChargingProfile"),
      QStringLiteral("GetChargingPrioritiesAvailable"),QStringLiteral("GetCurrentChargingPriority"),
      QStringLiteral("GetChargeStartAvailableThresholds"),QStringLiteral("GetChargeEndAvailableThresholds"),
      QStringLiteral("GetChargeType"),QStringLiteral("GetChargeStartThreshold"),QStringLiteral("GetChargeEndThreshold")},
      [this,gen,statusOverride](const QVariantMap& data) {
        if(!m_op.isCurrentRead(gen) || !m_client || !m_client->isConnected()) return;
        applyLoadedData(data, statusOverride);
      });
  }
  void applyLoadedData(const QVariantMap& data, const QString& statusOverride={}) {
    m_current=data;
    const auto populate=[](QComboBox* combo,const QVariant& json,const QString& current) {
      combo->clear();
      for(const auto& v:QJsonDocument::fromJson(json.toString().toUtf8()).array()) {
        const auto value=v.toString();
        const QString label=value==QLatin1String("stationary") ? QStringLiteral("Stationary (~80%)") :
          value==QLatin1String("balanced") ? QStringLiteral("Balanced (~90%)") :
          value==QLatin1String("high_capacity") ? QStringLiteral("High Capacity (100%)") :
          value==QLatin1String("charge_battery") ? QStringLiteral("Charge battery") :
          value==QLatin1String("performance") ? QStringLiteral("Performance") : value;
        combo->addItem(label,value);
      }
      combo->setCurrentIndex(combo->findData(current));
    };
    populate(m_mode,data.value(QStringLiteral("GetChargingProfilesAvailable")),data.value(QStringLiteral("GetCurrentChargingProfile")).toString());
    populate(m_priority,data.value(QStringLiteral("GetChargingPrioritiesAvailable")),data.value(QStringLiteral("GetCurrentChargingPriority")).toString());
    m_form->setRowVisible(m_mode,m_mode->count()>0);m_form->setRowVisible(m_priority,m_priority->count()>0);
    const auto starts=QJsonDocument::fromJson(data.value(QStringLiteral("GetChargeStartAvailableThresholds")).toString().toUtf8()).array();
    const auto ends=QJsonDocument::fromJson(data.value(QStringLiteral("GetChargeEndAvailableThresholds")).toString().toUtf8()).array();
    m_hasStartThreshold=!starts.isEmpty();
    m_thresholds=!ends.isEmpty();
    const int start=data.value(QStringLiteral("GetChargeStartThreshold"),-1).toInt(),end=data.value(QStringLiteral("GetChargeEndThreshold"),-1).toInt();
    const QString chargeType=data.value(QStringLiteral("GetChargeType")).toString();
    m_hasChargeType=!chargeType.isEmpty();
    m_limit->clear();
    const bool fullOk = m_hasChargeType || ends.contains(100);
    const bool reducedOk = ends.contains(90) && (!m_hasStartThreshold || starts.contains(60));
    const bool stationaryOk = ends.contains(80) && (!m_hasStartThreshold || starts.contains(40));
    if(fullOk) m_limit->addItem(QStringLiteral("Full capacity (100%)"),QStringLiteral("full"));
    if(m_hasStartThreshold) {
      if(reducedOk) m_limit->addItem(QStringLiteral("Reduced (60–90%)"),QStringLiteral("reduced"));
      if(stationaryOk) m_limit->addItem(QStringLiteral("Stationary (40–80%)"),QStringLiteral("stationary"));
    } else {
      if(reducedOk) m_limit->addItem(QStringLiteral("Reduced (90%)"),QStringLiteral("reduced"));
      if(stationaryOk) m_limit->addItem(QStringLiteral("Stationary (80%)"),QStringLiteral("stationary"));
    }
    const bool custom=m_hasChargeType ? (chargeType==QLatin1String("Custom")) : (end>=0 && end<100);
    QString preset=QStringLiteral("full");
    if(m_hasStartThreshold) {
      preset=custom && start==40 && end==80 ? QStringLiteral("stationary") : custom && start==60 && end==90 ? QStringLiteral("reduced") : QStringLiteral("full");
      if(custom && preset==QLatin1String("full") && start>=0 && end>=0) {m_limit->addItem(QStringLiteral("Current (%1–%2%)").arg(start).arg(end),QStringLiteral("current"));preset=QStringLiteral("current");}
    } else {
      preset=custom && end==80 ? QStringLiteral("stationary") : custom && end==90 ? QStringLiteral("reduced") : QStringLiteral("full");
      if(custom && preset==QLatin1String("full") && end>=0) {m_limit->addItem(QStringLiteral("Current (%1%)").arg(end),QStringLiteral("current"));preset=QStringLiteral("current");}
    }
    int presetIdx = m_limit->findData(preset);
    if(presetIdx < 0 && end >= 0) {
      const QString label = (m_hasStartThreshold && start >= 0)
        ? QStringLiteral("Current (%1–%2%)").arg(start).arg(end)
        : QStringLiteral("Current (%1%)").arg(end);
      m_limit->addItem(label, QStringLiteral("current"));
      presetIdx = m_limit->findData(QStringLiteral("current"));
    }
    m_thresholds = m_thresholds && m_limit->count() > 0;
    m_form->setRowVisible(m_limit,m_thresholds);
    if(m_limit->count() > 0) m_limit->setCurrentIndex(presetIdx >= 0 ? presetIdx : 0);
    const bool available=m_mode->count()>0 || m_priority->count()>0 || m_thresholds;
    setControlsEnabled(available);
    if(!statusOverride.isEmpty()) setStatusText(statusOverride);
    else setStatusText(available ? QStringLiteral("Global charging settings") : QStringLiteral("Charging controls are not supported by this device."));
  }
private:
  void setControlsEnabled(bool enabled) {
    const bool interactive=enabled && !readOnlyPreview && !m_op.busy && m_client && m_client->isConnected();
    if(m_mode) m_mode->setEnabled(interactive);
    if(m_priority) m_priority->setEnabled(interactive);
    if(m_limit) m_limit->setEnabled(interactive);
    if(m_apply) m_apply->setEnabled(interactive);
  }
  void setStatusText(const QString& text) {
    if(m_status->text()!=text) m_status->setText(text);
  }
  void apply() {
    if(readOnlyPreview || m_op.busy || !m_apply->isEnabled() || !m_client || !m_client->isConnected()) return;
    struct PendingOp {
      std::function<void(std::function<void(bool, const QString&)>)> dispatch;
    };
    QVector<PendingOp> ops;
    const auto mode=m_mode->currentData().toString(),priority=m_priority->currentData().toString();
    if(!mode.isEmpty() && mode!=m_current.value(QStringLiteral("GetCurrentChargingProfile")).toString()) {
      ops.push_back({[this,mode](auto cb){ m_client->setChargingProfileAsync(mode.toStdString(), this, std::move(cb)); }});
    }
    if(!priority.isEmpty() && priority!=m_current.value(QStringLiteral("GetCurrentChargingPriority")).toString()) {
      ops.push_back({[this,priority](auto cb){ m_client->setChargingPriorityAsync(priority.toStdString(), this, std::move(cb)); }});
    }
    const auto preset=m_limit->currentData().toString();
    if(m_thresholds && preset!=QLatin1String("current")) {
      const auto ends=QJsonDocument::fromJson(m_current.value(QStringLiteral("GetChargeEndAvailableThresholds")).toString().toUtf8()).array();
      const int curStart=m_current.value(QStringLiteral("GetChargeStartThreshold"),-1).toInt();
      const int curEnd=m_current.value(QStringLiteral("GetChargeEndThreshold"),-1).toInt();
      if(preset==QLatin1String("full")) {
        if(m_hasChargeType) {
          if(m_current.value(QStringLiteral("GetChargeType")).toString()!=QLatin1String("Standard")) {
            ops.push_back({[this](auto cb){ m_client->setChargeTypeAsync("Standard", this, std::move(cb)); }});
          }
        } else if(!ends.contains(100)) {
          setStatusText(QStringLiteral("This charge limit is not supported by the battery."));
          return;
        } else if(curEnd!=100) {
          ops.push_back({[this](auto cb){ m_client->setChargeEndThresholdAsync(100, this, std::move(cb)); }});
        }
      } else {
        const int start=preset==QLatin1String("stationary") ? 40 : 60,end=preset==QLatin1String("stationary") ? 80 : 90;
        // Only advertised presets can be selected on this hardware.
        const auto starts=QJsonDocument::fromJson(m_current.value(QStringLiteral("GetChargeStartAvailableThresholds")).toString().toUtf8()).array();
        if((m_hasStartThreshold && !starts.contains(start)) || !ends.contains(end)) {setStatusText(QStringLiteral("This charge limit is not supported by the battery."));return;}
        if(m_hasChargeType && m_current.value(QStringLiteral("GetChargeType")).toString()!=QLatin1String("Custom")) {
          ops.push_back({[this](auto cb){ m_client->setChargeTypeAsync("Custom", this, std::move(cb)); }});
        }
        if(!m_hasStartThreshold) {
          if(curEnd!=end) ops.push_back({[this,end](auto cb){ m_client->setChargeEndThresholdAsync(end, this, std::move(cb)); }});
        } else if(curEnd>=0 && end>curEnd) {
          if(curEnd!=end) ops.push_back({[this,end](auto cb){ m_client->setChargeEndThresholdAsync(end, this, std::move(cb)); }});
          if(curStart!=start) ops.push_back({[this,start](auto cb){ m_client->setChargeStartThresholdAsync(start, this, std::move(cb)); }});
        } else {
          if(curStart!=start) ops.push_back({[this,start](auto cb){ m_client->setChargeStartThresholdAsync(start, this, std::move(cb)); }});
          if(curEnd!=end) ops.push_back({[this,end](auto cb){ m_client->setChargeEndThresholdAsync(end, this, std::move(cb)); }});
        }
      }
    }
    if(ops.isEmpty()) {
      setStatusText(QStringLiteral("Charging settings saved."));
      return;
    }
    struct ApplyChain : std::enable_shared_from_this<ApplyChain> {
      QPointer<BatterySettingsWidget> self;
      QVector<PendingOp> ops;
      quint64 generation=0;
      qsizetype index=0;
      void runNext() {
        if(!self || !self->m_op.isCurrent(generation)) return;
        if(!self->m_client || !self->m_client->isConnected()) {
          self->m_op.finish(generation);
          return;
        }
        if(index>=ops.size()) {
          self->m_op.finish(generation);
          self->reload(QStringLiteral("Charging settings saved."));
          return;
        }
        const auto current=index++;
        auto keepAlive=shared_from_this();
        ops[current].dispatch([keepAlive](bool ok,const QString& errMsg) {
          if(!keepAlive->self || !keepAlive->self->m_op.isCurrent(keepAlive->generation)) return;
          if(!ok) {
            keepAlive->self->m_op.finish(keepAlive->generation);
            const QString errorText=errMsg.isEmpty()
              ? QStringLiteral("Failed to save charging settings.")
              : QStringLiteral("Failed to save charging settings: %1").arg(errMsg);
            keepAlive->self->reload(errorText);
            return;
          }
          keepAlive->runNext();
        });
      }
    };
    const auto gen=m_op.begin();
    auto chain=std::make_shared<ApplyChain>();
    chain->self=this;
    chain->ops=std::move(ops);
    chain->generation=gen;
    setControlsEnabled(false);
    setStatusText(QStringLiteral("Saving charging settings…"));
    chain->runNext();
  }
  UccdClient* m_client;
  QFormLayout* m_form;
  QComboBox *m_mode,*m_priority,*m_limit;
  QPushButton* m_apply;
  QLabel* m_status;
  QVariantMap m_current;
  AsyncOpSlot m_op;
  bool m_hasChargeType=false;
  bool m_hasStartThreshold=false;
  bool m_thresholds=false;
};
}
