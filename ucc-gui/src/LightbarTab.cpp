// SPDX-License-Identifier: GPL-3.0-or-later
#include "LightbarTab.hpp"
#include <QDebug>
#include "FluentTheme.hpp"
#include "PreviewMode.hpp"
#include "AsyncRead.hpp"
#include <QVBoxLayout>
#include <QHBoxLayout>
#include <QFormLayout>
#include <QTabWidget>
#include <QScrollArea>
#include <QJsonArray>
#include <QJsonDocument>
#include <QColorDialog>
#include <QPointer>
#include <QShowEvent>
#include <QWheelEvent>
namespace ucc {
namespace {
const QStringList &animationNames() {
  static const QStringList names = {
    QStringLiteral("Pulse (stays on)"), QStringLiteral("Pulse (stays off)"),
    QStringLiteral("Flash (stays off)"), QStringLiteral("Rainbow"),
    QStringLiteral("Police Strobe"), QStringLiteral("Disco")
  };
  return names;
}
class Selector:public QComboBox {public:using QComboBox::QComboBox;protected:void wheelEvent(QWheelEvent *e) override {e->ignore();}};
class Brightness:public QSpinBox {public:using QSpinBox::QSpinBox;protected:void wheelEvent(QWheelEvent *e) override {e->ignore();}};
QString saveFeedbackMessage(const QJsonObject &status,
                            const QString &hardwareKey,
                            const QString &subject) {
  if (status.isEmpty())
    return QStringLiteral("%1 settings saved (hardware status unavailable)").arg(subject);
  if (!status[hardwareKey].toBool(false))
    return QStringLiteral("%1 settings saved (hardware not detected)").arg(subject);
  if (!status[QStringLiteral("ok")].toBool(false)) {
    const QString err = status[QStringLiteral("error")].toString().trimmed();
    return err.isEmpty()
      ? QStringLiteral("%1 settings saved, but hardware apply failed").arg(subject)
      : QStringLiteral("%1 settings saved, but hardware apply failed: %2").arg(subject, err);
  }
  return QStringLiteral("%1 settings saved and applied").arg(subject);
}
}
LightbarTab::LightbarTab(UccdClient *client,QWidget *parent):QWidget(parent),m_client(client) {
  auto *outer=new QVBoxLayout(this);outer->setContentsMargins(0,0,0,0);
  auto *scroll=new QScrollArea(this);scroll->setWidgetResizable(true);scroll->setFrameShape(QFrame::NoFrame);
  outer->addWidget(scroll);
  auto *body=new QWidget;scroll->setWidget(body);
  auto *layout=new QVBoxLayout(body);layout->setContentsMargins(0,0,0,0);layout->setSpacing(16);
  auto *description=new QLabel("Front lightbar settings follow the effective power mode. Notifications animate the lightbar while the UCC session agent is running.");
  description->setWordWrap(true);description->setObjectName("muted");layout->addWidget(description);
  m_managed=new QCheckBox("Enable UCC lightbar control");m_managed->setObjectName("lightbarManaged");layout->addWidget(m_managed);
  auto *card=FluentTheme::createCard();auto *cardLayout=new QVBoxLayout(card);
  auto *tabs=new QTabWidget;tabs->setObjectName("lightbarModes");cardLayout->addWidget(tabs);layout->addWidget(card);
  const auto &modes = modeKeys();
  const auto &animations = animationNames();
  const QStringList presetNames = {
    QStringLiteral("Red"), QStringLiteral("Green"), QStringLiteral("Blue"),
    QStringLiteral("White"), QStringLiteral("Cyan"), QStringLiteral("Magenta"),
    QStringLiteral("Yellow")
  };
  const QList<QColor> presetColors = {Qt::red, Qt::green, Qt::blue, Qt::white, Qt::cyan, Qt::magenta, Qt::yellow};
  const QStringList tabTitles = {QStringLiteral("AC"), QStringLiteral("USB-C"), QStringLiteral("Battery")};
  for(int i=0;i<3;++i) {
    auto &mode=m_modes[static_cast<size_t>(i)];auto *page=new QWidget;auto *form=new QFormLayout(page);form->setContentsMargins(16,20,16,20);form->setSpacing(20);
    mode.enabled=new QCheckBox("Enable in this mode");mode.enabled->setObjectName("lightbarEnabled_"+modes[i]);form->addRow(mode.enabled);
    mode.animation=new Selector;mode.animation->setSizeAdjustPolicy(QComboBox::AdjustToMinimumContentsLengthWithIcon);mode.animation->setMinimumContentsLength(12);mode.animation->addItems(animations);mode.animation->setObjectName("lightbarAnimation_"+modes[i]);form->addRow("Notification animation",mode.animation);
    mode.brightness=new Brightness;mode.brightness->setRange(0,255);mode.brightness->setObjectName("lightbarBrightness_"+modes[i]);form->addRow("Brightness (0–255)",mode.brightness);
    mode.color=new Selector;mode.color->setSizeAdjustPolicy(QComboBox::AdjustToMinimumContentsLengthWithIcon);mode.color->setMinimumContentsLength(12);mode.color->setObjectName("lightbarColor_"+modes[i]);mode.color->addItem("Auto (majority keyboard color)","Auto");
    for(qsizetype n=0;n<presetNames.size();++n) mode.color->addItem(presetNames[n],presetColors[n].name());
    mode.color->addItem("Custom…","custom");form->addRow("Color",mode.color);
    mode.custom=new QPushButton("Choose custom color");form->addRow(QString(),mode.custom);
    connect(mode.custom,&QPushButton::clicked,this,[this,i] {
      if(readOnlyPreview || m_op.busy) return;
      const QPointer<LightbarTab> self(this);
      const QColor initial=m_modes[static_cast<size_t>(i)].rgb;
      const auto picked=QColorDialog::getColor(initial,this,"Lightbar color");
      if(!self || self->m_op.busy || !self->m_client || !self->m_client->isConnected() || !self->m_available) return;
      if(picked.isValid()) {
        auto &current=self->m_modes[static_cast<size_t>(i)];
        current.rgb=picked;
        current.custom->setText("Custom: "+picked.name());
        current.color->setCurrentIndex(current.color->findData("custom"));
        self->m_dirty=true;
      }
    });
    tabs->addTab(page,tabTitles[i]);
  }
  m_silent=new QCheckBox("Silent mode — suppress notification animations");m_silent->setObjectName("lightbarSilent");layout->addWidget(m_silent);
  m_welcome=new QCheckBox("Welcome animation when the daemon starts");m_welcome->setObjectName("lightbarWelcome");layout->addWidget(m_welcome);
  auto *buttons=new QHBoxLayout;auto *reloadButton=new QPushButton("Reload");buttons->addWidget(reloadButton);buttons->addStretch();
  m_test=new QPushButton("Test saved animation");m_test->setObjectName("testLightbar");buttons->addWidget(m_test);
  m_save=new QPushButton("Save and apply");m_save->setObjectName("saveLightbar");m_save->setProperty("primary",true);buttons->addWidget(m_save);layout->addLayout(buttons);
  auto *hint=new QLabel("Test uses the saved settings for the current effective power mode and bypasses Silent mode. A disabled mode stays off. Flash and Pulse (stays off) end off; the other animations restore the selected color.");
  hint->setWordWrap(true);hint->setObjectName("muted");layout->addWidget(hint);
  m_status=new QLabel;m_status->setObjectName("lightbarStatus");m_status->setTextFormat(Qt::PlainText);m_status->setWordWrap(true);layout->addWidget(m_status);layout->addStretch();
  setControlsEnabled(false);
  auto markDirty=[this]{if(!m_updatingUi) m_dirty=true;};
  connect(m_managed,&QCheckBox::toggled,this,markDirty);
  connect(m_silent,&QCheckBox::toggled,this,markDirty);
  connect(m_welcome,&QCheckBox::toggled,this,markDirty);
  for(auto &mode : m_modes) {
    connect(mode.enabled,&QCheckBox::toggled,this,markDirty);
    connect(mode.animation,QOverload<int>::of(&QComboBox::currentIndexChanged),this,markDirty);
    connect(mode.brightness,QOverload<int>::of(&QSpinBox::valueChanged),this,markDirty);
    connect(mode.color,QOverload<int>::of(&QComboBox::currentIndexChanged),this,markDirty);
  }
  connect(reloadButton,&QPushButton::clicked,this,[this]{reload(false);});
  connect(m_save,&QPushButton::clicked,this,&LightbarTab::save);
  connect(m_test,&QPushButton::clicked,this,[this] {
    if(readOnlyPreview || m_op.busy || m_testOp.busy || !m_client || !m_client->isConnected()) return;
    const auto testGen=m_testOp.begin();
    m_test->setEnabled(false);
    m_client->triggerLightbarAnimationAsync(true,this,[this,testGen](bool ok,const QString &errMsg) {
      if(!m_testOp.isCurrent(testGen)) return;
      m_testOp.finish(testGen);
      m_test->setEnabled(m_available && !readOnlyPreview && !m_op.busy && !m_testOp.busy && m_client && m_client->isConnected());
      if(!ok && !errMsg.isEmpty()) qWarning() << "TriggerLightbarAnimation failed:" << errMsg;
      emit message(ok ? QStringLiteral("Lightbar animation started") : (errMsg.isEmpty() ? QStringLiteral("Animation did not start; check hardware, control enable and the current power mode") : QStringLiteral("Animation did not start: %1").arg(errMsg)));
      showStatus();
    });
  });
  if(m_client) {
    connect(m_client,&UccdClient::connectionStatusChanged,this,[this](bool connected){
      if(connected) {resetAsyncOps();reload(false);}
      else {resetAsyncOps();m_available=false;m_dirty=false;setControlsEnabled(false);setStatusText(QStringLiteral("Lightbar status unavailable"));}
    });
    connect(m_client,&UccdClient::lightbarSettingsChanged,this,[this](const QString &){
      if(m_op.busy || m_dirty) return;
      m_op.invalidateReads();
      reload(true);
    });
    connect(m_client,&UccdClient::powerPolicyChanged,this,[this](const QString &){
      if(m_op.busy) return;
      if(isVisible()) {
        m_statusOp.invalidateReads();
        showStatus();
      } else {
        m_statusRefreshPending=true;
      }
    });
  }
  reload();
}
void LightbarTab::resetAsyncOps() {
  m_op.reset();
  m_testOp.reset();
  m_statusOp.reset();
  m_statusRefreshPending=false;
}
void LightbarTab::showEvent(QShowEvent *event) {
  QWidget::showEvent(event);
  if(m_statusRefreshPending) {
    m_statusRefreshPending=false;
    if(m_client && m_client->isConnected()) {
      m_statusOp.invalidateReads();
      showStatus();
    }
  }
}
void LightbarTab::setControlsEnabled(bool enabled) {
  const bool interactive=enabled && !readOnlyPreview && !m_op.busy && m_client && m_client->isConnected();
  m_managed->setEnabled(interactive);
  m_silent->setEnabled(interactive);
  m_welcome->setEnabled(interactive);
  m_save->setEnabled(interactive);
  m_test->setEnabled(interactive && !m_testOp.busy);
  for(auto &mode : m_modes) {
    mode.enabled->setEnabled(interactive);
    mode.animation->setEnabled(interactive);
    mode.color->setEnabled(interactive);
    mode.brightness->setEnabled(interactive);
    mode.custom->setEnabled(interactive);
  }
}
void LightbarTab::setStatusText(const QString &text) {
  if(m_status->text() != text)
    m_status->setText(text);
}
void LightbarTab::applyStatusObject(const QJsonObject &status) {
  const bool statusReady=!status.isEmpty() && m_client && m_client->isConnected();
  if(!statusReady) {
    setControlsEnabled(false);
    setStatusText(QStringLiteral("Lightbar status unavailable"));
    return;
  }
  setControlsEnabled(m_available);
  if(!status[QStringLiteral("available")].toBool()) {
    setStatusText(QStringLiteral("Lightbar hardware not detected. Settings can still be saved."));
    return;
  }
  QString text=QStringLiteral("%1 zones · Hardware brightness 0–%2 · Mode: %3 · %4")
    .arg(status[QStringLiteral("zones")].toInt())
    .arg(status[QStringLiteral("maxBrightness")].toInt())
    .arg(status[QStringLiteral("mode")].toString(),
         status[QStringLiteral("managed")].toBool()
           ? QStringLiteral("UCC control enabled")
           : QStringLiteral("UCC control disabled"));
  if(!status[QStringLiteral("ok")].toBool(true))
    text += QStringLiteral(" · ") + status[QStringLiteral("error")].toString();
  setStatusText(text);
}
void LightbarTab::reload(bool preserveDirty) {
  if(m_op.busy) return;
  if(!m_client || !m_client->isConnected()) {
    setControlsEnabled(false);
    setStatusText(QStringLiteral("Lightbar status unavailable"));
    return;
  }
  const auto gen=m_op.beginRead();
  const auto statusGen=m_statusOp.beginRead();
  readUccdBatch(this,{QStringLiteral("GetLightbarSettingsJSON"),QStringLiteral("GetLightbarStatusJSON")},
    [this,gen,statusGen,preserveDirty](const QVariantMap &values) {
      if(!m_op.isCurrentRead(gen)) return;
      if(preserveDirty && m_dirty) return;
      const auto settingsIt=values.constFind(QStringLiteral("GetLightbarSettingsJSON"));
      const auto doc=(settingsIt!=values.constEnd())
        ? QJsonDocument::fromJson(settingsIt.value().toString().toUtf8())
        : QJsonDocument();
      const bool available=doc.isObject() && doc.object()[QStringLiteral("power_settings")].isObject();
      m_available=available;
      if(!available) {
        setControlsEnabled(false);
        setStatusText(QStringLiteral("Lightbar controls require the updated UCC daemon."));
        return;
      }
      m_updatingUi=true;
      m_settings=doc.object();
      m_managed->setChecked(m_settings[QStringLiteral("managed")].toBool());
      m_silent->setChecked(m_settings[QStringLiteral("silent_mode")].toBool());
      m_welcome->setChecked(m_settings[QStringLiteral("welcome_anim")].toBool());
      const auto powerSettings=m_settings[QStringLiteral("power_settings")].toObject();
      const auto &modes=modeKeys();
      for(int i=0;i<3;++i) {
        auto &mode=m_modes[static_cast<size_t>(i)];
        const auto source=powerSettings[modes[i]].toObject();
        mode.enabled->setChecked(source[QStringLiteral("enabled")].toBool());
        mode.brightness->setValue(source[QStringLiteral("brightness_val")].toInt());
        mode.animation->setCurrentIndex(qMax(0,mode.animation->findText(source[QStringLiteral("mode")].toString())));
        const auto rgb=source[QStringLiteral("color_mode")].toArray();
        if(rgb.size()==3) {
          mode.rgb=QColor(qBound(0,rgb[0].toInt(),255),qBound(0,rgb[1].toInt(),255),qBound(0,rgb[2].toInt(),255));
          const int preset=mode.color->findData(mode.rgb.name());
          mode.color->setCurrentIndex(preset<0 ? mode.color->findData(QStringLiteral("custom")) : preset);
        } else {
          mode.color->setCurrentIndex(0);
        }
        const QString customText=QStringLiteral("Custom: ")+mode.rgb.name();
        if(mode.custom->text()!=customText)
          mode.custom->setText(customText);
      }
      m_updatingUi=false;
      m_dirty=false;
      if(m_statusOp.isCurrentRead(statusGen)) {
        const auto statusIt=values.constFind(QStringLiteral("GetLightbarStatusJSON"));
        const auto status=(statusIt!=values.constEnd())
          ? QJsonDocument::fromJson(statusIt.value().toString().toUtf8()).object()
          : QJsonObject();
        applyStatusObject(status);
      } else {
        setControlsEnabled(m_available);
      }
    });
}
QJsonObject LightbarTab::collect() const {
  auto settings=m_settings;
  settings[QStringLiteral("managed")]=m_managed->isChecked();
  settings[QStringLiteral("silent_mode")]=m_silent->isChecked();
  settings[QStringLiteral("welcome_anim")]=m_welcome->isChecked();
  auto profiles=settings[QStringLiteral("power_settings")].toObject();
  const auto &modes=modeKeys();
  for(int i=0;i<3;++i) {
    const auto &mode=m_modes[static_cast<size_t>(i)];auto p=profiles[modes[i]].toObject();
    p[QStringLiteral("enabled")]=mode.enabled->isChecked();
    p[QStringLiteral("brightness_val")]=mode.brightness->value();
    p[QStringLiteral("mode")]=mode.animation->currentText();
    const auto selected=mode.color->currentData().toString();
    if(selected==QLatin1String("Auto")) p[QStringLiteral("color_mode")]=QStringLiteral("Auto");
    else {const auto color=selected==QLatin1String("custom") ? mode.rgb : QColor(selected);p[QStringLiteral("color_mode")]=QJsonArray{color.red(),color.green(),color.blue()};}
    profiles[modes[i]]=p;
  }
  settings[QStringLiteral("power_settings")]=profiles;
  return settings;
}
void LightbarTab::save() {
  if(readOnlyPreview || m_op.busy || !m_client || !m_client->isConnected()) return;
  auto frontOnly=collect();
  frontOnly.remove(QStringLiteral("lid_logo"));
  m_testOp.reset();
  m_statusOp.invalidateReads();
  const auto gen=m_op.begin();
  setControlsEnabled(false);
  setStatusText(QStringLiteral("Saving lightbar settings..."));
  const auto payload=QJsonDocument(frontOnly).toJson(QJsonDocument::Compact).toStdString();
  m_client->setLightbarSettingsJSONAsync(payload,this,[this,gen,frontOnly](bool ok,const QString &errMsg) {
    if(!m_op.isCurrent(gen)) return;
    if(ok) {
      for(auto it=frontOnly.constBegin(); it!=frontOnly.constEnd(); ++it)
        m_settings[it.key()]=it.value();
    }
    readUccdAsync(this,QStringLiteral("GetLightbarStatusJSON"),{},[this,gen,ok,errMsg](std::optional<QVariant> val) {
      if(!m_op.isCurrent(gen)) return;
      m_op.finish(gen);
      const auto status=val ? QJsonDocument::fromJson(val->toString().toUtf8()).object() : QJsonObject();
      if(ok) {
        m_dirty=false;
        applyStatusObject(status);
        emit message(saveFeedbackMessage(status, QStringLiteral("available"), QStringLiteral("Lightbar")));
      } else {
        setControlsEnabled(m_available);
        const QString statusErr=status[QStringLiteral("error")].toString();
        const QString err=errMsg.isEmpty() ? statusErr : errMsg;
        const QString text=err.isEmpty() ? QStringLiteral("Lightbar settings could not be saved") : QStringLiteral("Lightbar settings could not be applied: %1").arg(err);
        setStatusText(text);
        emit message(text);
      }
    });
  });
}
void LightbarTab::showStatus() {
  if(m_op.busy || !m_client || !m_client->isConnected()) return;
  const auto readGen=m_statusOp.beginRead();
  const auto opGen=m_op.gen;
  readUccdAsync(this,QStringLiteral("GetLightbarStatusJSON"),{},[this,readGen,opGen](std::optional<QVariant> val) {
    if(!m_statusOp.isCurrentRead(readGen) || opGen!=m_op.gen || m_op.busy) return;
    const auto status=val ? QJsonDocument::fromJson(val->toString().toUtf8()).object() : QJsonObject();
    applyStatusObject(status);
  });
}

LogoTab::LogoTab(UccdClient *client,QWidget *parent):QWidget(parent),m_client(client) {
  setObjectName("logoLightingPage");
  auto *outer=new QVBoxLayout(this);outer->setContentsMargins(0,0,0,0);
  auto *scroll=new QScrollArea(this);scroll->setWidgetResizable(true);scroll->setFrameShape(QFrame::NoFrame);
  outer->addWidget(scroll);
  auto *body=new QWidget;scroll->setWidget(body);
  auto *layout=new QVBoxLayout(body);layout->setContentsMargins(0,0,0,0);layout->setSpacing(16);

  auto *description=new QLabel("Control the lid logo RGB LED independently of the front lightbar.");
  description->setWordWrap(true);description->setObjectName("muted");layout->addWidget(description);

  auto *card=FluentTheme::createCard();card->setProperty("role","lidLogoCard");
  auto *form=new QFormLayout(card);form->setContentsMargins(20,18,20,18);form->setSpacing(14);
  auto *title=new QLabel("Lid logo LED");title->setObjectName("cardTitle");form->addRow(title);
  m_enabled=new QCheckBox("Enable lid logo backlight");m_enabled->setObjectName("lidLogoEnabled");form->addRow(m_enabled);
  m_brightness=new Brightness;m_brightness->setRange(0,255);m_brightness->setValue(255);m_brightness->setObjectName("lidLogoBrightness");form->addRow("Brightness (0–255)",m_brightness);
  m_colorButton=new QPushButton("Color: #ffffff");m_colorButton->setObjectName("lidLogoColor");form->addRow("Color",m_colorButton);
  connect(m_colorButton,&QPushButton::clicked,this,[this] {
    if(readOnlyPreview || m_op.busy) return;
    const QPointer<LogoTab> self(this);
    const QColor initial=m_rgb;
    const auto picked=QColorDialog::getColor(initial,this,"Lid logo color");
    if(!self || self->m_op.busy || !self->m_client || !self->m_client->isConnected() || !self->m_hasLidLogo) return;
    if(picked.isValid()) {
      self->m_rgb=picked;
      self->m_colorButton->setText("Color: "+picked.name());
      self->m_dirty=true;
    }
  });
  layout->addWidget(card);

  auto *buttons=new QHBoxLayout;
  auto *reloadButton=new QPushButton("Reload");buttons->addWidget(reloadButton);buttons->addStretch();
  m_save=new QPushButton("Save and apply");m_save->setObjectName("saveLidLogo");m_save->setProperty("primary",true);buttons->addWidget(m_save);
  layout->addLayout(buttons);

  m_status=new QLabel;m_status->setObjectName("lidLogoStatus");m_status->setTextFormat(Qt::PlainText);m_status->setWordWrap(true);layout->addWidget(m_status);
  layout->addStretch(1);

  setControlsEnabled(false);
  auto markDirty=[this]{if(!m_updatingUi) m_dirty=true;};
  connect(m_enabled,&QCheckBox::toggled,this,markDirty);
  connect(m_brightness,QOverload<int>::of(&QSpinBox::valueChanged),this,markDirty);
  connect(reloadButton,&QPushButton::clicked,this,[this]{reload(false);});
  connect(m_save,&QPushButton::clicked,this,&LogoTab::save);
  if(m_client) {
    connect(m_client,&UccdClient::connectionStatusChanged,this,[this](bool connected){
      if(connected) {m_op.reset();reload(false);}
      else {m_op.reset();m_hasLidLogo=false;m_dirty=false;setControlsEnabled(false);setStatusText(QStringLiteral("Lid logo status unavailable"));}
    });
    connect(m_client,&UccdClient::lightbarSettingsChanged,this,[this](const QString &){
      if(m_op.busy || m_dirty) return;
      m_op.invalidateReads();
      reload(true);
    });
  }
  reload();
}

void LogoTab::setControlsEnabled(bool enabled) {
  const bool interactive=enabled && m_hasLidLogo && !readOnlyPreview && !m_op.busy && m_client && m_client->isConnected();
  m_enabled->setEnabled(interactive);
  m_brightness->setEnabled(interactive);
  m_colorButton->setEnabled(interactive);
  m_save->setEnabled(interactive);
}

void LogoTab::setStatusText(const QString &text) {
  if(m_status->text() != text)
    m_status->setText(text);
}

void LogoTab::applyStatusObject(const QJsonObject &status) {
  const bool statusReady=!status.isEmpty() && m_client && m_client->isConnected();
  if(!statusReady) {
    m_hasLidLogo=false;
    setControlsEnabled(false);
    setStatusText(QStringLiteral("Lid logo status unavailable"));
    return;
  }
  m_hasLidLogo=status[QStringLiteral("hasLidLogo")].toBool();
  setControlsEnabled(true);
  if(!m_hasLidLogo) {
    setStatusText(QStringLiteral("Lid logo LED hardware not detected on this device."));
    return;
  }
  QString text=m_enabled->isChecked()
    ? QStringLiteral("Lid logo LED detected · Enabled")
    : QStringLiteral("Lid logo LED detected · Disabled");
  if(!status[QStringLiteral("ok")].toBool(true))
    text += QStringLiteral(" · ") + status[QStringLiteral("error")].toString();
  setStatusText(text);
}

void LogoTab::reload(bool preserveDirty) {
  if(m_op.busy) return;
  if(!m_client || !m_client->isConnected()) {
    setControlsEnabled(false);
    setStatusText(QStringLiteral("Lid logo status unavailable"));
    return;
  }
  const auto gen=m_op.beginRead();
  readUccdBatch(this,{QStringLiteral("GetLightbarSettingsJSON"),QStringLiteral("GetLightbarStatusJSON")},
    [this,gen,preserveDirty](const QVariantMap &values) {
      if(!m_op.isCurrentRead(gen)) return;
      if(preserveDirty && m_dirty) return;
      const auto settingsIt=values.constFind(QStringLiteral("GetLightbarSettingsJSON"));
      const auto doc=(settingsIt!=values.constEnd())
        ? QJsonDocument::fromJson(settingsIt.value().toString().toUtf8())
        : QJsonDocument();
      const bool available=doc.isObject() && doc.object()[QStringLiteral("power_settings")].isObject();
      if(!available) {
        m_hasLidLogo=false;
        setControlsEnabled(false);
        setStatusText(QStringLiteral("Lid logo controls require the updated UCC daemon."));
        return;
      }
      m_updatingUi=true;
      const QJsonObject root=doc.object();
      if(root[QStringLiteral("lid_logo")].isObject()) {
        m_logoSettings=root[QStringLiteral("lid_logo")].toObject();
        m_enabled->setChecked(m_logoSettings[QStringLiteral("enabled")].toBool(false));
        m_brightness->setValue(qBound(0,m_logoSettings[QStringLiteral("brightness")].toInt(255),255));
        const auto rgb=m_logoSettings[QStringLiteral("color")].toArray();
        if(rgb.size()==3) m_rgb=QColor(qBound(0,rgb[0].toInt(255),255),qBound(0,rgb[1].toInt(255),255),qBound(0,rgb[2].toInt(255),255));
        else m_rgb=Qt::white;
      } else {
        m_logoSettings=QJsonObject();
        m_enabled->setChecked(false);
        m_brightness->setValue(255);
        m_rgb=Qt::white;
      }
      const QString colorText=QStringLiteral("Color: ")+m_rgb.name();
      if(m_colorButton->text()!=colorText)
        m_colorButton->setText(colorText);
      m_updatingUi=false;
      m_dirty=false;
      const auto statusIt=values.constFind(QStringLiteral("GetLightbarStatusJSON"));
      const auto status=(statusIt!=values.constEnd())
        ? QJsonDocument::fromJson(statusIt.value().toString().toUtf8()).object()
        : QJsonObject();
      applyStatusObject(status);
    });
}

void LogoTab::save() {
  if(readOnlyPreview || m_op.busy || !m_hasLidLogo || !m_client || !m_client->isConnected()) return;
  QJsonObject logo;
  logo[QStringLiteral("enabled")]=m_enabled->isChecked();
  logo[QStringLiteral("brightness")]=m_brightness->value();
  logo[QStringLiteral("color")]=QJsonArray{m_rgb.red(),m_rgb.green(),m_rgb.blue()};
  QJsonObject logoOnly;
  logoOnly[QStringLiteral("lid_logo")]=logo;
  const auto gen=m_op.begin();
  setControlsEnabled(false);
  setStatusText(QStringLiteral("Saving lid logo settings..."));
  const auto payload=QJsonDocument(logoOnly).toJson(QJsonDocument::Compact).toStdString();
  m_client->setLightbarSettingsJSONAsync(payload,this,[this,gen,logo](bool ok,const QString &errMsg) {
    if(!m_op.isCurrent(gen)) return;
    readUccdAsync(this,QStringLiteral("GetLightbarStatusJSON"),{},[this,gen,ok,errMsg,logo](std::optional<QVariant> val) {
      if(!m_op.isCurrent(gen)) return;
      m_op.finish(gen);
      const auto status=val ? QJsonDocument::fromJson(val->toString().toUtf8()).object() : QJsonObject();
      if(ok) {
        m_dirty=false;
        m_logoSettings[QStringLiteral("enabled")]=logo[QStringLiteral("enabled")];
        m_logoSettings[QStringLiteral("brightness")]=logo[QStringLiteral("brightness")];
        m_logoSettings[QStringLiteral("color")]=logo[QStringLiteral("color")];
        applyStatusObject(status);
        emit message(saveFeedbackMessage(status, QStringLiteral("hasLidLogo"), QStringLiteral("Lid logo")));
      } else {
        setControlsEnabled(true);
        const QString statusErr=status[QStringLiteral("error")].toString();
        const QString err=errMsg.isEmpty() ? statusErr : errMsg;
        const QString text=err.isEmpty() ? QStringLiteral("Lid logo settings could not be applied") : QStringLiteral("Lid logo error: %1").arg(err);
        setStatusText(text);
        emit message(text);
      }
    });
  });
}
}
