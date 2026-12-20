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

#include "DashboardTab.hpp"
#include "FluentToggle.hpp"
#include "PreviewMode.hpp"
#include <QLineEdit>
#include <QMainWindow>
#include <QStatusBar>
#include "FluentTheme.hpp"
#include <QListWidget>
#include "HardwareTab.hpp"
#include <QScrollArea>
#include <QTabWidget>
#include <limits>
#include <tuple>
#include "SystemMonitor.hpp"
#include "ProfileManager.hpp"
#include <QTimer>

#include <QWidget>
#include <QVBoxLayout>
#include <QHBoxLayout>
#include <QGridLayout>
#include <QLabel>
#include <QFrame>
#include "CommonTypes.hpp"
#include "AsyncRead.hpp"
#include "DriverHealth.hpp"
#include <QJsonDocument>
#include <QSignalBlocker>

namespace
{

QString formatFanSpeed( const QString &fanSpeed )
{
  QString display = "---";

  if ( fanSpeed.endsWith( " %" ) || fanSpeed.endsWith( "%" ) )
  {
    QString num = fanSpeed;
    if ( fanSpeed.endsWith( " %" ) )
      num = fanSpeed.left( fanSpeed.size() - 2 ).trimmed();
    else
      num = fanSpeed.left( fanSpeed.size() - 1 ).trimmed();

    bool ok = false;
    int pct = num.toInt( &ok );
    if ( ok && pct >= 0 )
      display = QString::number( pct );
  }
  else if ( fanSpeed.endsWith( " RPM" ) )
  {
    QString rpmStr = fanSpeed.left( fanSpeed.size() - 4 ).trimmed();
    bool ok = false;
    int rpm = rpmStr.toInt( &ok );

    if ( ok && rpm > 0 )
    {
      int pct = rpm / 60;
      display = QString::number( pct );
    }
  }

  return display;
}

}


namespace ucc
{

DashboardTab::DashboardTab( SystemMonitor *systemMonitor, ProfileManager *profileManager, bool waterCoolerSupported,
                            QWidget *parent )
  : QWidget( parent )
  , m_systemMonitor( systemMonitor )
  , m_profileManager( profileManager )
  , m_uccdClient( profileManager ? profileManager->getClient() : nullptr )
  , m_waterCoolerSupported( waterCoolerSupported )
{
  setupUI();
  connectSignals();
  m_driverHealthTimer = new QTimer( this );
  connect( m_driverHealthTimer, &QTimer::timeout, this, &DashboardTab::refreshDriverHealth );

  // Initialize water cooler status polling only if supported
  if ( m_waterCoolerSupported )
  {
    m_waterCoolerPollTimer = new QTimer( this );
    connect( m_waterCoolerPollTimer, &QTimer::timeout, this, &DashboardTab::updateWaterCoolerStatus );
    const bool daemonAvailable = ( !m_uccdClient || m_uccdClient->isConnected() );
    if ( daemonAvailable )
    {
      const quint64 gen = m_waterCoolerEnableOp.beginRead();
      readUccdAsync( this, "IsWaterCoolerEnabled", {}, [this, gen]( std::optional<QVariant> value ) {
        if ( !m_waterCoolerEnableOp.isCurrentRead( gen ) || m_wcEnableBusy || !m_waterCoolerSupported ||
             ( m_uccdClient && !m_uccdClient->isConnected() ) )
          return;
        if ( value )
        {
          const bool wcEnabled = value->toBool();
          setWaterCoolerEnabled( wcEnabled );
          emit waterCoolerEnableSynced( wcEnabled );
        }
        else
          updateWaterCoolerStatus();
      } );
    }
  }
}

void DashboardTab::setWaterCoolerSupported( bool supported )
{
  m_waterCoolerEnableOp.reset();
  m_waterCoolerSupported = supported;
  if ( m_waterCoolerHeader )
    m_waterCoolerHeader->setVisible( supported );
  if ( m_waterCoolerCard )
    m_waterCoolerCard->setVisible( supported );
  if ( supported )
  {
    if ( !m_waterCoolerPollTimer )
    {
      m_waterCoolerPollTimer = new QTimer( this );
      connect( m_waterCoolerPollTimer, &QTimer::timeout, this, &DashboardTab::updateWaterCoolerStatus );
    }
    const bool daemonAvailable = ( !m_uccdClient || m_uccdClient->isConnected() );
    if ( daemonAvailable )
    {
      const quint64 gen = m_waterCoolerEnableOp.beginRead();
      readUccdAsync( this, QStringLiteral( "IsWaterCoolerEnabled" ), {}, [this, gen]( std::optional< QVariant > value ) {
        if ( !m_waterCoolerEnableOp.isCurrentRead( gen ) || m_wcEnableBusy || !m_waterCoolerSupported ||
             ( m_uccdClient && !m_uccdClient->isConnected() ) )
          return;
        if ( value )
        {
          const bool wcEnabled = value->toBool();
          setWaterCoolerEnabled( wcEnabled );
          emit waterCoolerEnableSynced( wcEnabled );
        }
        else
          updateWaterCoolerStatus();
      } );
    }
  }
  updateWaterCoolerPolling();
}

void DashboardTab::showEvent( QShowEvent *event )
{
  QWidget::showEvent( event );
  const bool daemonAvailable = ( !m_uccdClient || m_uccdClient->isConnected() );
  if ( daemonAvailable && m_driverHealthTimer && !m_driverHealthTimer->isActive() )
    m_driverHealthTimer->start( 5000 );
  refreshDriverHealth();
  updateWaterCoolerPolling();
  if ( daemonAvailable && m_waterCoolerSupported )
    updateWaterCoolerStatus();
}

void DashboardTab::hideEvent( QHideEvent *event )
{
  QWidget::hideEvent( event );
  setActive( false );
}

void DashboardTab::setActive( bool active )
{
  const bool daemonAvailable = ( !m_uccdClient || m_uccdClient->isConnected() );
  const bool minimized = ( window() && window()->isMinimized() );
  if ( !active || minimized || !isVisible() || !daemonAvailable )
  {
    if ( m_driverHealthTimer )
      m_driverHealthTimer->stop();
    if ( m_waterCoolerPollTimer )
      m_waterCoolerPollTimer->stop();
    return;
  }
  if ( m_driverHealthTimer && !m_driverHealthTimer->isActive() )
    m_driverHealthTimer->start( 5000 );
  updateWaterCoolerPolling();
}

void DashboardTab::refreshDriverHealth()
{
  if(m_uccdClient && !m_uccdClient->isConnected())
  {
    setDriverHealth(unavailableDriverHealth());
    return;
  }
  if(m_driverHealthOp.busy || !isVisible() || (window() && window()->isMinimized())) return;
  const quint64 gen=m_driverHealthOp.begin();
  readUccdAsync(this,"GetDriverHealthJSON",{},[this,gen](std::optional<QVariant> value){
    if(!m_driverHealthOp.isCurrent(gen)) return;
    m_driverHealthOp.finish(gen);
    if(m_uccdClient && !m_uccdClient->isConnected()) return;
    const auto status=value ? QJsonDocument::fromJson(value->toString().toUtf8()).object() : QJsonObject{};
    setDriverHealth(status.contains("healthy") ? status : unavailableDriverHealth());
  });
}
void DashboardTab::setSystemInfo( const QString &cpuModel, const QString &dGpuModel, const QString &iGpuModel )
{
  m_cpuModel = cpuModel;
  m_dGpuModel = dGpuModel;
  m_iGpuModel = iGpuModel;
  if ( m_cpuModelLabel )
  {
    m_cpuModelLabel->setTextFormat( Qt::PlainText );
    m_cpuModelLabel->setText( m_cpuModel.isEmpty() ? QStringLiteral( "Processor" ) : m_cpuModel );
  }
  if ( m_gpuHeaderLabel )
  {
    m_gpuHeaderLabel->setTextFormat( Qt::PlainText );
    if ( m_showingIGpu )
      m_gpuHeaderLabel->setText( m_iGpuModel.isEmpty() ? QStringLiteral( "Integrated GPU" ) : m_iGpuModel );
    else
      m_gpuHeaderLabel->setText( !m_dGpuModel.isEmpty() ? m_dGpuModel : ( m_iGpuModel.isEmpty() ? QStringLiteral( "Graphics processor" ) : m_iGpuModel ) );
  }
}

void DashboardTab::setDriverHealth(const QJsonObject &status)
{
  const bool healthy = status.value(QStringLiteral("healthy")).toBool();
  const QJsonValue deadmanVal = status.contains(QStringLiteral("deadman_supported"))
    ? status.value(QStringLiteral("deadman_supported"))
    : status.value(QStringLiteral("deadmanSupported"));
  const bool deadmanUnsupported = deadmanVal.isBool() && !deadmanVal.toBool();
  const QJsonValue deadmanStatusVal = status.contains(QStringLiteral("deadman_status"))
    ? status.value(QStringLiteral("deadman_status"))
    : status.value(QStringLiteral("deadmanStatus"));
  const bool deadmanNotApplicable =
    deadmanStatusVal.toString().trimmed() == QStringLiteral("not_applicable");
  const QJsonValue deadmanWarningVal = status.contains(QStringLiteral("deadman_warning"))
    ? status.value(QStringLiteral("deadman_warning"))
    : status.value(QStringLiteral("deadmanWarning"));
  const QString deadmanWarning = deadmanWarningVal.toString().trimmed();
  const bool deadmanWarningFlag = deadmanWarningVal.isBool() && deadmanWarningVal.toBool();
  const bool showDeadmanBanner =
    !deadmanNotApplicable && (deadmanUnsupported || deadmanWarningFlag || !deadmanWarning.isEmpty());

  QString bannerText = healthy ? QString{} : status.value(QStringLiteral("message")).toString().trimmed();
  if (showDeadmanBanner)
  {
    const QString warningText = deadmanWarning.isEmpty()
      ? QStringLiteral("Kernel dead-man switch unavailable: upgrade uwcc-rs DKMS")
      : deadmanWarning;
    if (bannerText.isEmpty())
      bannerText = warningText;
    else if (!bannerText.contains(warningText))
      bannerText.append(QStringLiteral("\n") + warningText);
  }

  m_driverHealthBanner->setText(bannerText);
  m_driverHealthBanner->setVisible(!healthy || showDeadmanBanner);
}

void DashboardTab::setupUI()
{
  auto *outer=new QVBoxLayout(this);outer->setContentsMargins(0,0,0,0);
  auto *scroll=new QScrollArea(this);scroll->setWidgetResizable(true);outer->addWidget(scroll);
  auto *body=new QWidget;scroll->setWidget(body);
  auto *layout=new QVBoxLayout(body);layout->setContentsMargins(0,0,0,0);layout->setSpacing(16);
  m_driverHealthBanner=new QLabel(body);m_driverHealthBanner->setObjectName("driverHealthBanner");
  m_driverHealthBanner->setWordWrap(true);m_driverHealthBanner->setTextFormat(Qt::PlainText);
  m_driverHealthBanner->setTextInteractionFlags(Qt::TextSelectableByMouse);m_driverHealthBanner->setMargin(16);
  m_driverHealthBanner->hide();layout->addWidget(m_driverHealthBanner);
  auto title=[](const QString &text){auto *label=new QLabel(text);label->setObjectName("cardTitle");return label;};
  auto muted=[](const QString &text){auto *label=new QLabel(text);label->setObjectName("muted");label->setWordWrap(true);return label;};
  auto value=[](QLabel *&label,const QString &unit,bool large){
    auto *row=new QWidget;auto *l=new QHBoxLayout(row);l->setContentsMargins(0,0,0,0);l->setSpacing(5);
    label=new QLabel("—");label->setObjectName(large ? "heroValue" : "metricValue");
    l->addWidget(label,0,Qt::AlignBaseline);auto *u=new QLabel(unit);u->setObjectName(large ? "heroUnit" : "metricUnit");l->addWidget(u,0,Qt::AlignBaseline);l->addStretch();return row;
  };
  auto *profile=FluentTheme::createCard();auto *profileLayout=new QHBoxLayout(profile);profileLayout->setContentsMargins(24,18,24,18);
  auto *profileText=new QVBoxLayout;profileText->setSpacing(6);profileText->addWidget(muted("Active profile"));
  m_activeProfileLabel=new QLabel(QStringLiteral("—"));m_activeProfileLabel->setObjectName("sectionTitle");
  m_activeProfileLabel->setTextFormat(Qt::PlainText);
  updateActiveProfileLabel();
  profileText->addWidget(m_activeProfileLabel);profileText->addWidget(muted("Power, cooling and lighting"));profileLayout->addLayout(profileText,1);
  auto *manage=new QPushButton("Manage profiles");profileLayout->addWidget(manage);
  connect(manage,&QPushButton::clicked,this,[this]{if(auto *pages=window()->findChild<QTabWidget*>("pages")) pages->setCurrentIndex(1);});
  layout->addWidget(profile);
  auto *metrics=new QHBoxLayout;metrics->setSpacing(16);
  auto addMetrics=[&](QVBoxLayout *l,QLabel *&temperature,QLabel *&fan,QLabel *&frequency,QLabel *&power,QLabel **fanRpm=nullptr,const char *rpmObjectName=nullptr){
    l->setSpacing(0);
    l->addSpacing(4);
    auto *statsWidget=new QWidget;statsWidget->setObjectName("primaryMetrics");
    auto *stats=new QGridLayout(statsWidget);stats->setContentsMargins(0,0,0,0);stats->setHorizontalSpacing(8);stats->setVerticalSpacing(4);
    int col=0;
    for(auto field: {std::tuple<QString,QString,QLabel**>{"Temperature","°C",&temperature},{"Fan","%",&fan},{"Frequency","GHz",&frequency},{"Power","W",&power}}){
      auto *caption=muted(std::get<0>(field));caption->setWordWrap(false);
      stats->addWidget(caption,0,col);
      if(col==2 && fanRpm){
        auto *fanCell=new QWidget;auto *fanCol=new QVBoxLayout(fanCell);fanCol->setContentsMargins(0,0,0,0);fanCol->setSpacing(1);
        fanCol->addWidget(value(*std::get<2>(field),std::get<1>(field),false));
        auto *rpmLabel=muted("");rpmLabel->setWordWrap(false);
        if(rpmObjectName) rpmLabel->setObjectName(rpmObjectName);
        rpmLabel->hide();
        *fanRpm=rpmLabel;
        fanCol->addWidget(rpmLabel);
        stats->addWidget(fanCell,1,col,Qt::AlignTop);
      } else {
        stats->addWidget(value(*std::get<2>(field),std::get<1>(field),col==0),1,col,col==0 ? Qt::AlignBottom : Qt::AlignTop);
      }
      stats->setColumnStretch(col,1);
      if(col<6){auto *line=new QFrame;line->setObjectName("metricDivider");line->setFixedWidth(1);stats->addWidget(line,0,col+1,2,1);}
      col+=2;
    }
    l->addWidget(statsWidget);
  };
  auto *cpu=FluentTheme::createCard();auto *cpuLayout=new QVBoxLayout(cpu);cpuLayout->setContentsMargins(16,16,16,16);cpuLayout->setSpacing(0);
  auto *cpuHead=title("CPU");cpuHead->setMinimumHeight(24);cpuLayout->addWidget(cpuHead);cpuLayout->addSpacing(4);
  m_cpuModelLabel=muted("Processor");m_cpuModelLabel->setMinimumHeight(28);m_cpuModelLabel->setAlignment(Qt::AlignLeft|Qt::AlignTop);cpuLayout->addWidget(m_cpuModelLabel);
  addMetrics(cpuLayout,m_cpuTempLabel,m_fanSpeedLabel,m_cpuFrequencyLabel,m_cpuPowerLabel,&m_fanRpmLabel,"cpuFanRpmLabel");
  m_cpuLimitsSpacer=new QWidget;m_cpuLimitsSpacer->setFixedHeight(12);m_cpuLimitsSpacer->hide();
  m_cpuLimitsRow=new QWidget;m_cpuLimitsRow->setObjectName("cpuLimitsRow");m_cpuLimitsRow->setAttribute(Qt::WA_StyledBackground);
  auto *cpuLimitsLayout=new QVBoxLayout(m_cpuLimitsRow);cpuLimitsLayout->setContentsMargins(12,10,12,10);cpuLimitsLayout->setSpacing(3);
  auto *cpuLimitsCaption=new QLabel("Power & thermal limits");cpuLimitsCaption->setObjectName("limitsCaption");cpuLimitsCaption->setWordWrap(false);
  m_cpuLimitsLabel=new QLabel("");m_cpuLimitsLabel->setObjectName("cpuLimitsLabel");m_cpuLimitsLabel->setWordWrap(true);
  cpuLimitsLayout->addWidget(cpuLimitsCaption);
  cpuLimitsLayout->addWidget(m_cpuLimitsLabel);
  m_cpuLimitsRow->hide();cpuLayout->addStretch(1);cpuLayout->addWidget(m_cpuLimitsSpacer);cpuLayout->addWidget(m_cpuLimitsRow);
  metrics->addWidget(cpu,1);
  auto *gpu=FluentTheme::createCard();auto *gpuLayout=new QVBoxLayout(gpu);gpuLayout->setContentsMargins(16,16,16,16);gpuLayout->setSpacing(0);
  auto *gpuHeader=new QWidget;gpuHeader->setMinimumHeight(24);auto *gpuHead=new QHBoxLayout(gpuHeader);gpuHead->setContentsMargins(0,0,0,0);gpuHead->addWidget(title("GPU"),1);
  m_gpuToggleButton=new QPushButton("Show iGPU");m_gpuToggleButton->setStyleSheet("padding: 3px 8px; min-height: 14px;");m_gpuToggleButton->hide();gpuHead->addWidget(m_gpuToggleButton);gpuLayout->addWidget(gpuHeader);gpuLayout->addSpacing(4);
  m_gpuHeaderLabel=muted("Graphics processor");
  m_gpuHeaderLabel->setMinimumHeight(28);m_gpuHeaderLabel->setAlignment(Qt::AlignLeft|Qt::AlignTop);gpuLayout->addWidget(m_gpuHeaderLabel);
  m_dGpuGaugeContainer=new QWidget;auto *dLayout=new QVBoxLayout(m_dGpuGaugeContainer);dLayout->setContentsMargins(0,0,0,0);dLayout->setSpacing(0);
  addMetrics(dLayout,m_gpuTempLabel,m_gpuFanSpeedLabel,m_gpuFrequencyLabel,m_gpuPowerLabel,&m_gpuFanRpmLabel,"gpuFanRpmLabel");
  m_dGpuExtraHSep=new QFrame;m_dGpuExtraHSep->setFrameShape(QFrame::NoFrame);m_dGpuExtraHSep->setFixedHeight(12);m_dGpuExtraHSep->hide();
  m_dGpuExtraRow=new QWidget;m_dGpuExtraRow->setObjectName("gpuDetails");m_dGpuExtraRow->setAttribute(Qt::WA_StyledBackground);
  auto *gpuDetailsVBox=new QVBoxLayout(m_dGpuExtraRow);gpuDetailsVBox->setContentsMargins(12,10,12,10);gpuDetailsVBox->setSpacing(8);
  m_gpuNvmlMetricsWidget=new QWidget;
  auto *extra=new QGridLayout(m_gpuNvmlMetricsWidget);extra->setContentsMargins(0,0,0,0);extra->setHorizontalSpacing(8);extra->setVerticalSpacing(4);
  int col=0;
  for(auto field: {std::tuple<QString,QString,QLabel**>{"GPU load","%",&m_gpuComputeUtilLabel},{"VRAM load","%",&m_gpuMemoryUtilLabel},{"P-State","",&m_gpuPstateLabel},{"Clock offset","MHz",&m_gpuClockOffsetLabel}}){
    const int row=col/2,column=(col%2)*3;
    auto *caption=muted(std::get<0>(field));caption->setWordWrap(false);
    extra->addWidget(caption,row,column);
    auto *reading=value(*std::get<2>(field),std::get<1>(field),false);
    (*std::get<2>(field))->setObjectName("detailValue");
    extra->addWidget(reading,row,column+1);extra->setColumnStretch(column+1,1);++col;
  }
  auto *detailDivider=new QFrame;detailDivider->setObjectName("metricDivider");detailDivider->setFixedWidth(1);extra->addWidget(detailDivider,0,2,2,1);
  gpuDetailsVBox->addWidget(m_gpuNvmlMetricsWidget);
  m_gpuPowerLimitsDivider=new QFrame;m_gpuPowerLimitsDivider->setObjectName("limitsDivider");m_gpuPowerLimitsDivider->setFixedHeight(1);m_gpuPowerLimitsDivider->hide();
  gpuDetailsVBox->addWidget(m_gpuPowerLimitsDivider);
  m_gpuPowerLimitsContainer=new QWidget;
  auto *gpuLimitsLayout=new QHBoxLayout(m_gpuPowerLimitsContainer);gpuLimitsLayout->setContentsMargins(0,0,0,0);gpuLimitsLayout->setSpacing(8);
  auto *gpuLimitsCaption=new QLabel("Power limits");gpuLimitsCaption->setObjectName("limitsCaption");gpuLimitsCaption->setWordWrap(false);
  m_gpuPowerLimitsLabel=new QLabel("");m_gpuPowerLimitsLabel->setObjectName("gpuPowerLimitsLabel");m_gpuPowerLimitsLabel->setWordWrap(true);m_gpuPowerLimitsLabel->setAlignment(Qt::AlignRight|Qt::AlignVCenter);m_gpuPowerLimitsLabel->hide();
  gpuLimitsLayout->addWidget(gpuLimitsCaption);
  gpuLimitsLayout->addWidget(m_gpuPowerLimitsLabel,1);
  m_gpuPowerLimitsContainer->hide();
  gpuDetailsVBox->addWidget(m_gpuPowerLimitsContainer);
  m_dGpuExtraRow->hide();dLayout->addStretch(1);dLayout->addWidget(m_dGpuExtraHSep);dLayout->addWidget(m_dGpuExtraRow);gpuLayout->addWidget(m_dGpuGaugeContainer,1);
  m_iGpuGaugeContainer=new QWidget;auto *iLayout=new QVBoxLayout(m_iGpuGaugeContainer);iLayout->setContentsMargins(0,0,0,0);iLayout->setSpacing(0);iLayout->setAlignment(Qt::AlignTop);
  QLabel *iGpuFanSpeedLabel=nullptr;
  addMetrics(iLayout,m_iGpuTempLabel,iGpuFanSpeedLabel,m_iGpuFrequencyLabel,m_iGpuPowerLabel);iLayout->addStretch(1);m_iGpuGaugeContainer->hide();gpuLayout->addWidget(m_iGpuGaugeContainer,1);metrics->addWidget(gpu,1);
  layout->addLayout(metrics);
  m_waterCoolerHeader=title("Water cooler");m_waterCoolerHeader->setVisible(m_waterCoolerSupported);
  m_waterCoolerStatusLabel=new QLabel("Disconnected");
  m_waterCoolerEnableCheckBox=new FluentToggle("Enabled");m_waterCoolerEnableCheckBox->setObjectName("waterCoolerEnabledToggle");m_waterCoolerEnableCheckBox->setMinimumWidth(qMax(140,m_waterCoolerEnableCheckBox->sizeHint().width()));m_waterCoolerEnableCheckBox->setAccessibleName("Water cooler enabled");m_waterCoolerEnableCheckBox->setChecked(WATER_COOLER_INITIAL_STATE);m_waterCoolerEnableCheckBox->setEnabled(!readOnlyPreview && (!m_uccdClient || m_uccdClient->isConnected()) && !m_wcEnableBusy);
  auto *water=FluentTheme::createCard();auto *waterLayout=new QHBoxLayout(water);waterLayout->setContentsMargins(16,16,16,16);waterLayout->setSpacing(12);
  auto *waterText=new QVBoxLayout;waterText->addWidget(m_waterCoolerHeader);waterText->addWidget(m_waterCoolerStatusLabel);waterLayout->addLayout(waterText,1);
  auto *waterValues=new QWidget;auto *waterValuesLayout=new QHBoxLayout(waterValues);waterValuesLayout->setContentsMargins(0,0,0,0);
  waterValuesLayout->setSpacing(12);
  auto makeSelector=[&](const QString &name,const QString &caption){
    auto *column=new QVBoxLayout;column->setSpacing(4);column->addWidget(muted(caption));
    auto *combo=FluentTheme::createSelector();combo->setObjectName(name);combo->setFixedWidth(92);
    // Display exact telemetry even when it is not one of the requested presets.
    combo->setEditable(true);combo->lineEdit()->setReadOnly(true);combo->lineEdit()->setFocusPolicy(Qt::NoFocus);
    column->addWidget(combo);waterValuesLayout->addLayout(column);return combo;
  };
  m_waterCoolerFanSelector=makeSelector("waterCoolerFanSelector","Fan");
  m_waterCoolerFanSelector->addItem("Auto",-1);
  for(int percent:{20,40,60,70,80,90,100}) m_waterCoolerFanSelector->addItem(QString::number(percent)+"%",percent);
  m_waterCoolerPumpSelector=makeSelector("waterCoolerPumpSelector","Pump");
  m_waterCoolerPumpSelector->addItem("Off",static_cast<int>(PumpVoltage::Off));
  m_waterCoolerPumpSelector->addItem("7 V",static_cast<int>(PumpVoltage::V7));
  m_waterCoolerPumpSelector->addItem("8 V",static_cast<int>(PumpVoltage::V8));
  m_waterCoolerPumpSelector->addItem("11 V",static_cast<int>(PumpVoltage::V11));
  for(auto *combo:{m_waterCoolerFanSelector,m_waterCoolerPumpSelector}) {
    combo->setCurrentIndex(-1);combo->setEditText("—");combo->setEnabled(readOnlyPreview);
  }
  connect(m_waterCoolerFanSelector,&QComboBox::activated,this,[this](int index){
    if(readOnlyPreview){m_previewFanEdited=true;return;}
    if(index<0 || !m_profileManager || !m_profileManager->getClient()) return;
    const int speed=m_waterCoolerFanSelector->itemData(index).toInt();
    m_waterCoolerReadOp.reset();
    const quint64 gen=m_wcFanWriteOp.begin();
    m_waterCoolerFanSelector->setEnabled(false);
    auto onDone=[this,speed,gen](bool applied,const QString &err){
      if(!m_wcFanWriteOp.isCurrent(gen)) return;
      m_wcFanWriteOp.finish(gen);
      m_waterCoolerFanSelector->setEnabled(!readOnlyPreview && m_waterCoolerConnected && m_waterCoolerEnableCheckBox && m_waterCoolerEnableCheckBox->isChecked());
      if(applied) {
        m_waterCoolerReadOp.reset();
        m_waterCoolerAutoControl=speed<0;
        emit waterCoolerManualChanged(speed<0, speed<0 ? "Water cooler automatic control enabled" : QString("Water cooler fan set to %1%").arg(speed));
      } else {
        refreshWaterCoolerStatus();
        if (auto *mw = qobject_cast<QMainWindow *>(window())) {
          if (auto *sb = mw->statusBar()) {
            const QString msg = err.isEmpty()
              ? tr("Failed to update water cooler fan speed")
              : tr("Failed to update water cooler fan speed: %1").arg(err);
            sb->showMessage(msg, 5000);
          }
        }
      }
    };
    if(speed<0)
      m_profileManager->getClient()->setWaterCoolerAutoControlAsync(true,this,std::move(onDone));
    else
      m_profileManager->getClient()->setWaterCoolerFanSpeedAsync(speed,this,std::move(onDone));
  });
  connect(m_waterCoolerPumpSelector,&QComboBox::activated,this,[this](int index){
    if(readOnlyPreview){m_previewPumpEdited=true;return;}
    if(index<0 || !m_profileManager || !m_profileManager->getClient()) return;
    const int voltage=m_waterCoolerPumpSelector->itemData(index).toInt();
    if(voltage!=0 && voltage!=2 && voltage!=3 && voltage!=4) {
      refreshWaterCoolerStatus();
      if (auto *mw = qobject_cast<QMainWindow *>(window())) {
        if (auto *sb = mw->statusBar()) {
          sb->showMessage(tr("Unsupported pump voltage code (12V is disallowed)"), 4000);
        }
      }
      return;
    }
    const QString label=m_waterCoolerPumpSelector->itemText(index);
    m_waterCoolerReadOp.reset();
    const quint64 gen=m_wcPumpWriteOp.begin();
    m_waterCoolerPumpSelector->setEnabled(false);
    m_profileManager->getClient()->setWaterCoolerPumpVoltageAsync(voltage,this,[this,label,gen](bool applied,const QString &err){
      if(!m_wcPumpWriteOp.isCurrent(gen)) return;
      m_wcPumpWriteOp.finish(gen);
      m_waterCoolerPumpSelector->setEnabled(!readOnlyPreview && m_waterCoolerConnected && m_waterCoolerEnableCheckBox && m_waterCoolerEnableCheckBox->isChecked());
      if(applied) {
        m_waterCoolerReadOp.reset();
        m_waterCoolerAutoControl=false;
        emit waterCoolerManualChanged(false,"Water cooler pump set to "+label);
      } else {
        refreshWaterCoolerStatus();
        if (auto *mw = qobject_cast<QMainWindow *>(window())) {
          if (auto *sb = mw->statusBar()) {
            const QString msg = err.isEmpty()
              ? tr("Failed to set water cooler pump voltage")
              : tr("Failed to set water cooler pump voltage: %1").arg(err);
            sb->showMessage(msg, 5000);
          }
        }
      }
    });
  });
  m_waterCoolerGrid=new QGridLayout;m_waterCoolerGrid->addWidget(waterValues,0,0);waterLayout->addLayout(m_waterCoolerGrid);
  waterLayout->addWidget(m_waterCoolerEnableCheckBox,0,Qt::AlignBottom);
  auto *waterControls=new QPushButton("Open controls");waterLayout->addWidget(waterControls,0,Qt::AlignBottom);
  connect(waterControls,&QPushButton::clicked,this,[this]{if(auto *navigation=window()->findChild<QListWidget *>("navigation")) navigation->setCurrentRow(3);});
  m_waterCoolerCard = water;
  m_waterCoolerCard->setVisible(m_waterCoolerSupported);layout->addWidget(m_waterCoolerCard);
  if (m_systemMonitor)
    layout->addWidget(new HardwareTab(m_systemMonitor,body,m_uccdClient));
  layout->addStretch();
}

void DashboardTab::connectSignals()
{
  if ( m_systemMonitor )
  {
    connect( m_systemMonitor, &SystemMonitor::cpuTempChanged,
             this, &DashboardTab::onCpuTempChanged );
    connect( m_systemMonitor, &SystemMonitor::cpuFrequencyChanged,
             this, &DashboardTab::onCpuFrequencyChanged );
    connect( m_systemMonitor, &SystemMonitor::cpuPowerChanged,
             this, &DashboardTab::onCpuPowerChanged );
    connect( m_systemMonitor, &SystemMonitor::gpuTempChanged,
             this, &DashboardTab::onGpuTempChanged );
    connect( m_systemMonitor, &SystemMonitor::gpuFrequencyChanged,
             this, &DashboardTab::onGpuFrequencyChanged );
    connect( m_systemMonitor, &SystemMonitor::gpuPowerChanged,
             this, &DashboardTab::onGpuPowerChanged );
    connect( m_systemMonitor, &SystemMonitor::iGpuFrequencyChanged,
             this, &DashboardTab::onIGpuFrequencyChanged );
    connect( m_systemMonitor, &SystemMonitor::iGpuPowerChanged,
             this, &DashboardTab::onIGpuPowerChanged );
    connect( m_systemMonitor, &SystemMonitor::iGpuTempChanged,
             this, &DashboardTab::onIGpuTempChanged );
    connect( m_systemMonitor, &SystemMonitor::fanSpeedChanged,
             this, &DashboardTab::onFanSpeedChanged );
    connect( m_systemMonitor, &SystemMonitor::gpuFanSpeedChanged,
             this, &DashboardTab::onGpuFanSpeedChanged );
    connect( m_systemMonitor, &SystemMonitor::cpuFanRpmChanged,
             this, &DashboardTab::onCpuFanRpmChanged );
    connect( m_systemMonitor, &SystemMonitor::gpuFanRpmChanged,
             this, &DashboardTab::onGpuFanRpmChanged );
    onCpuFanRpmChanged();
    onGpuFanRpmChanged();
    connect( m_systemMonitor, &SystemMonitor::dGpuComputeUtilChanged,
             this, &DashboardTab::onDGpuComputeUtilChanged );
    connect( m_systemMonitor, &SystemMonitor::dGpuMemoryUtilChanged,
             this, &DashboardTab::onDGpuMemoryUtilChanged );
    connect( m_systemMonitor, &SystemMonitor::dGpuPstateChanged,
             this, &DashboardTab::onDGpuPstateChanged );
    connect( m_systemMonitor, &SystemMonitor::dGpuGrClockOffsetChanged,
             this, &DashboardTab::onDGpuClockOffsetsChanged );
    connect( m_systemMonitor, &SystemMonitor::dGpuMemClockOffsetChanged,
             this, &DashboardTab::onDGpuClockOffsetsChanged );
    connect( m_systemMonitor, &SystemMonitor::cpuLimitsChanged,
             this, &DashboardTab::onCpuLimitsChanged );
    connect( m_systemMonitor, &SystemMonitor::dGpuLimitsChanged,
             this, &DashboardTab::onDGpuLimitsChanged );
    onCpuLimitsChanged();
    onDGpuLimitsChanged();
  }

  // Connect to profile manager for active profile changes and renames
  if ( m_profileManager )
  {
    connect( m_profileManager, &ProfileManager::activeProfileChanged,
             this, &DashboardTab::updateActiveProfileLabel );
    connect( m_profileManager, &ProfileManager::activeProfileIndexChanged,
             this, &DashboardTab::updateActiveProfileLabel );
    connect( m_profileManager, &ProfileManager::allProfilesChanged,
             this, &DashboardTab::updateActiveProfileLabel );
  }


  // Water cooler enable switch -> emit signal for cross-tab sync and update status
  connect( m_waterCoolerEnableCheckBox, &QCheckBox::toggled,
           this, [this]() {
             if ( readOnlyPreview ) return;
             m_waterCoolerEnableOp.reset();
             emit waterCoolerEnableChanged( m_waterCoolerEnableCheckBox->isChecked() );
           } );

  if ( m_uccdClient )
  {
    connect( m_uccdClient, &UccdClient::connectionStatusChanged,
             this, &DashboardTab::onConnectionStatusChanged );
  }

  // GPU toggle button switches between dGPU and iGPU views
  connect( m_gpuToggleButton, &QPushButton::clicked, this, [this]() {
    switchGpuView( !m_showingIGpu );
  } );
}

void DashboardTab::updateWaterCoolerPolling()
{
  if ( !m_waterCoolerPollTimer )
    return;
  const bool daemonAvailable = ( !m_uccdClient || m_uccdClient->isConnected() );
  const bool minimized = ( window() && window()->isMinimized() );
  const bool shouldPoll = daemonAvailable
    && m_waterCoolerSupported
    && isVisible()
    && !minimized
    && m_waterCoolerEnableCheckBox
    && m_waterCoolerEnableCheckBox->isChecked();
  if ( shouldPoll )
  {
    if ( !m_waterCoolerPollTimer->isActive() )
      m_waterCoolerPollTimer->start( 2000 );
  }
  else if ( m_waterCoolerPollTimer->isActive() )
  {
    m_waterCoolerPollTimer->stop();
  }
}

void DashboardTab::updateWaterCoolerStatus()
{
  refreshWaterCoolerStatus(false);
}

void DashboardTab::refreshWaterCoolerStatus(bool forceRefresh)
{
  if (!m_waterCoolerSupported || !m_waterCoolerHeader ||
      (m_uccdClient && !m_uccdClient->isConnected())) return;
  const bool hiddenOrMinimized = !isVisible() || (window() && window()->isMinimized());

  auto setWCStatus = [ this ]( const bool connected )
  {
    if ( m_waterCoolerGrid )
    {
      for ( int i = 0; i < m_waterCoolerGrid->count(); ++i )
      {
        if ( QWidget *w = m_waterCoolerGrid->itemAt( i )->widget() )
          w->setVisible( connected );
      }
    }

    m_waterCoolerHeader->setVisible( true );
  };

  // Keep the visible card and status bar in sync.
  auto emitStatus = [this]( const QString &statusText )
  {
    if ( m_waterCoolerStatusLabel->text() != statusText )
      m_waterCoolerStatusLabel->setText( statusText );
    if ( m_lastEmittedWaterCoolerStatus != statusText )
    {
      m_lastEmittedWaterCoolerStatus = statusText;
      emit waterCoolerStatusChanged(
        QString("Water Cooler: %1").arg(statusText) );
    }
  };

  const bool wcEnabled = m_waterCoolerEnableCheckBox ? m_waterCoolerEnableCheckBox->isChecked() : false;
  if ( !wcEnabled )
  {
    m_waterCoolerReadOp.reset();
    m_waterCoolerConnected = false;
    if ( m_waterCoolerFanSelector )
      m_waterCoolerFanSelector->setEnabled( readOnlyPreview && !m_wcFanWriteOp.busy );
    if ( m_waterCoolerPumpSelector )
      m_waterCoolerPumpSelector->setEnabled( readOnlyPreview && !m_wcPumpWriteOp.busy );
    emitStatus( QStringLiteral("Disabled") );
    setWCStatus( false );
    return;
  }

  if ( !forceRefresh && hiddenOrMinimized ) return;
  if ( m_waterCoolerReadOp.busy || m_wcFanWriteOp.busy || m_wcPumpWriteOp.busy ) return;
  const quint64 gen = m_waterCoolerReadOp.begin();
  static const QStringList kWcMethods = {
    QStringLiteral("GetWaterCoolerAvailable"),
    QStringLiteral("GetWaterCoolerConnected"),
    QStringLiteral("IsWaterCoolerAutoControlEnabled"),
    QStringLiteral("GetWaterCoolerFanSpeed"),
    QStringLiteral("GetWaterCoolerPumpLevel")
  };
  readUccdBatch(this, kWcMethods, [this, gen, forceRefresh, setWCStatus, emitStatus](const QVariantMap &values) {
    if (!m_waterCoolerReadOp.isCurrent(gen)) return;
    m_waterCoolerReadOp.finish(gen);
    if ((!forceRefresh && (!isVisible() || (window() && window()->isMinimized()))) || !m_waterCoolerSupported ||
        (m_uccdClient && !m_uccdClient->isConnected()) ||
        !values.contains("GetWaterCoolerAvailable") || !values.contains("GetWaterCoolerConnected")) return;
    const bool scanning = values.value("GetWaterCoolerAvailable").toBool();
    const bool connected = values.value("GetWaterCoolerConnected").toBool();
    m_waterCoolerConnected = connected;
    // Only user activation dispatches commands; polling only reflects current state.
    m_waterCoolerAutoControl=values.value("IsWaterCoolerAutoControlEnabled",true).toBool();
    const bool manualAllowed=connected && m_waterCoolerEnableCheckBox->isChecked();
    const QString comboTip = readOnlyPreview
      ? QStringLiteral("Preview: selection is not applied to hardware")
      : QStringLiteral("Selection applies immediately; manual values turn off automatic fan and pump control");
    m_waterCoolerFanSelector->setEnabled((readOnlyPreview || manualAllowed) && !m_wcFanWriteOp.busy);
    QString fanTip = comboTip;
    m_waterCoolerPumpSelector->setEnabled((readOnlyPreview || manualAllowed) && !m_wcPumpWriteOp.busy);
    if (m_waterCoolerPumpSelector->toolTip() != comboTip)
      m_waterCoolerPumpSelector->setToolTip(comboTip);
    if (const auto fanIt = values.constFind(QStringLiteral("GetWaterCoolerFanSpeed"));
        !m_wcFanWriteOp.busy && !m_previewFanEdited && fanIt != values.cend()) {
      const QVariant &fanVar = fanIt.value();
      bool fanOk = false;
      const int rawSpeed = (fanVar.typeId() != QMetaType::Bool) ? fanVar.toInt(&fanOk) : -1;
      const int speed = (fanOk && rawSpeed >= 0 && rawSpeed <= 100) ? rawSpeed : -1;
      const int index = m_waterCoolerFanSelector->findData(m_waterCoolerAutoControl ? -1 : speed);
      if (m_waterCoolerFanSelector->currentIndex() != index)
        m_waterCoolerFanSelector->setCurrentIndex(index);
      if (index < 0) {
        const QString txt = speed >= 0 ? QString::number(speed) + QLatin1Char('%') : QStringLiteral("—");
        if (m_waterCoolerFanSelector->currentText() != txt)
          m_waterCoolerFanSelector->setEditText(txt);
      }
      if (m_waterCoolerAutoControl) {
        fanTip = speed >= 0
          ? QStringLiteral("Auto · current fan speed: ") + QString::number(speed) + QLatin1Char('%')
          : QStringLiteral("Auto · current fan speed: —");
      }
    }
    if (m_waterCoolerFanSelector->toolTip() != fanTip)
      m_waterCoolerFanSelector->setToolTip(fanTip);
    if (const auto pumpIt = values.constFind(QStringLiteral("GetWaterCoolerPumpLevel"));
        !m_wcPumpWriteOp.busy && !m_previewPumpEdited && pumpIt != values.cend()) {
      const QVariant &pumpVar = pumpIt.value();
      bool pumpOk = false;
      const int pumpCode = (pumpVar.typeId() != QMetaType::Bool) ? pumpVar.toInt(&pumpOk) : -1;
      const bool validPump = pumpOk && (pumpCode == 0 || pumpCode == 2 || pumpCode == 3 || pumpCode == 4);
      const int index = validPump ? m_waterCoolerPumpSelector->findData(pumpCode) : -1;
      if (m_waterCoolerPumpSelector->currentIndex() != index)
        m_waterCoolerPumpSelector->setCurrentIndex(index);
      if (index < 0 && m_waterCoolerPumpSelector->currentText() != QStringLiteral("—"))
        m_waterCoolerPumpSelector->setEditText(QStringLiteral("—"));
    }

    // Check if water cooler is enabled
    const bool enabled = m_waterCoolerEnableCheckBox ? m_waterCoolerEnableCheckBox->isChecked() : false;

    // Status progression: Disabled -> Disconnected -> Searching -> Connected
    if ( !enabled )
    {
      emitStatus( QStringLiteral("Disabled") );
      setWCStatus( false );
    }
    else if ( connected )
    {
      emitStatus( QStringLiteral("Connected") );
      setWCStatus( true );
    }
    else if ( scanning )
    {
      // GetWaterCoolerAvailable == true means the daemon is actively scanning
      emitStatus( QStringLiteral("Searching...") );
      setWCStatus( false );
    }
    else
    {
      emitStatus( QStringLiteral("Disconnected") );
      setWCStatus( false );
    }
  });
}

void DashboardTab::refreshWaterCoolerStatus()
{
  updateWaterCoolerStatus();
}

// Dashboard slots
void DashboardTab::onCpuTempChanged()
{
  QString temp = m_systemMonitor->cpuTemp().replace( "°C", "" ).trimmed();
  bool ok = false;
  int tempValue = temp.toInt( &ok );

  if ( ok && tempValue > 0 )
  {
    m_cpuTempLabel->setText( temp );
  }
  else
  {
    m_cpuTempLabel->setText( "---" );
  }
}

void DashboardTab::onCpuFrequencyChanged()
{
  QString freq = m_systemMonitor->cpuFrequency();

  if ( freq.endsWith( " MHz" ) )
  {
    bool ok = false;
    double mhz = freq.left( freq.size() - 4 ).trimmed().toDouble( &ok );

    if ( ok )
    {
      if ( mhz > 0.0 )
      {
        double ghz = mhz / 1000.0;
        m_cpuFrequencyLabel->setText( QString::number( ghz, 'f', 1 ) );
        return;
      }
      m_cpuFrequencyLabel->setText( "--" );
      return;
    }
  }
  m_cpuFrequencyLabel->setText( freq.isEmpty() ? "--" : freq );
}

void DashboardTab::onCpuPowerChanged()
{
  QString power = m_systemMonitor->cpuPower();
  QString trimmed = power.replace( " W", "" ).trimmed();
  bool ok = false;
  double watts = trimmed.toDouble( &ok );

  if ( ok && watts > 0.0 )
  {
    m_cpuPowerLabel->setText( QString::number( watts, 'f', 1 ) );
    return;
  }
  m_cpuPowerLabel->setText( "--" );
}

void DashboardTab::onGpuTempChanged()
{
  QString temp = m_systemMonitor->gpuTemp().replace( "°C", "" ).trimmed();
  bool ok = false;
  int tempValue = temp.toInt( &ok );

  if ( ok && tempValue > 0 )
  {
    m_gpuTempLabel->setText( temp );
    if ( !m_hasDGpuData ) { m_hasDGpuData = true; updateGpuSwitchVisibility(); }
  }
  else
  {
    m_gpuTempLabel->setText( "---" );
  }
}

void DashboardTab::onGpuFrequencyChanged()
{
  QString freq = m_systemMonitor->gpuFrequency();

  if ( freq.endsWith( " MHz" ) )
  {
    bool ok = false;
    double mhz = freq.left( freq.size() - 4 ).trimmed().toDouble( &ok );

    if ( ok )
    {
      if ( mhz > 0.0 )
      {
        double ghz = mhz / 1000.0;
        m_gpuFrequencyLabel->setText( QString::number( ghz, 'f', 1 ) );
        if ( !m_hasDGpuData ) { m_hasDGpuData = true; updateGpuSwitchVisibility(); }
        return;
      }
      m_gpuFrequencyLabel->setText( "--" );
      return;
    }
  }
  m_gpuFrequencyLabel->setText( freq.isEmpty() ? "--" : freq );
}

void DashboardTab::onGpuPowerChanged()
{
  QString power = m_systemMonitor->gpuPower();
  QString trimmed = power.replace( " W", "" ).trimmed();
  bool ok = false;
  double watts = trimmed.toDouble( &ok );

  if ( ok && watts > 0.0 )
  {
    m_gpuPowerLabel->setText( QString::number( watts, 'f', 1 ) );
    if ( !m_hasDGpuData ) { m_hasDGpuData = true; updateGpuSwitchVisibility(); }
    return;
  }
  m_gpuPowerLabel->setText( "--" );
}

void DashboardTab::onIGpuFrequencyChanged()
{
  QString freq = m_systemMonitor->iGpuFrequency();

  if ( freq.endsWith( " MHz" ) )
  {
    bool ok = false;
    double mhz = freq.left( freq.size() - 4 ).trimmed().toDouble( &ok );

    if ( ok )
    {
      if ( mhz >= 0.0 )
      {
        double ghz = mhz / 1000.0;
        m_iGpuFrequencyLabel->setText( QString::number( ghz, 'f', 2 ) );
        if ( mhz > 0.0 && !m_hasIGpuData ) { m_hasIGpuData = true; updateGpuSwitchVisibility(); }
        return;
      }
      m_iGpuFrequencyLabel->setText( "--" );
      return;
    }
  }
  m_iGpuFrequencyLabel->setText( freq.isEmpty() ? "--" : freq );
}

void DashboardTab::onIGpuPowerChanged()
{
  QString power = m_systemMonitor->iGpuPower();
  QString trimmed = power.replace( " W", "" ).trimmed();
  bool ok = false;
  double watts = trimmed.toDouble( &ok );

  if ( ok && watts >= 0.0 )
  {
    m_iGpuPowerLabel->setText( QString::number( watts, 'f', 1 ) );
    if ( watts > 0.0 && !m_hasIGpuData ) { m_hasIGpuData = true; updateGpuSwitchVisibility(); }
    return;
  }
  m_iGpuPowerLabel->setText( "--" );
}

void DashboardTab::onIGpuTempChanged()
{
  QString temp = m_systemMonitor->iGpuTemp().replace( "°C", "" ).trimmed();
  bool ok = false;
  int tempValue = temp.toInt( &ok );

  if ( ok && tempValue > 0 )
  {
    m_iGpuTempLabel->setText( temp );
    if ( !m_hasIGpuData ) { m_hasIGpuData = true; updateGpuSwitchVisibility(); }
  }
  else
  {
    m_iGpuTempLabel->setText( "---" );
  }
}

// Note: status is determined by daemon; this function queries it and updates label/color
// (The DBus-backed implementation is the single source of truth.)

void DashboardTab::onFanSpeedChanged()
{
  m_fanSpeedLabel->setText( formatFanSpeed( m_systemMonitor->cpuFanSpeed() ) );
}

void DashboardTab::onGpuFanSpeedChanged()
{
  m_gpuFanSpeedLabel->setText( formatFanSpeed( m_systemMonitor->gpuFanSpeed() ) );
}

void DashboardTab::onCpuFanRpmChanged()
{
  if ( !m_fanRpmLabel )
    return;
  const int rpm = m_systemMonitor->cpuFanRpm();
  if ( rpm >= 0 )
  {
    m_fanRpmLabel->setText( QString::number( rpm ) + QStringLiteral( " RPM" ) );
    m_fanRpmLabel->show();
  }
  else
  {
    m_fanRpmLabel->hide();
  }
}

void DashboardTab::onGpuFanRpmChanged()
{
  if ( !m_gpuFanRpmLabel )
    return;
  const int rpm = m_systemMonitor->gpuFanRpm();
  if ( rpm >= 0 )
  {
    m_gpuFanRpmLabel->setText( QString::number( rpm ) + QStringLiteral( " RPM" ) );
    m_gpuFanRpmLabel->show();
  }
  else
  {
    m_gpuFanRpmLabel->hide();
  }
}

QString DashboardTab::formatCpuLimitsSummary( int pl1W, int pl2W, int pl4W, int tccLimitC, const QString &pmscMode )
{
  QStringList parts;

  QStringList plParts;
  if ( pl1W > 0 )
    plParts << QStringLiteral( "PL1 %1W" ).arg( pl1W );
  if ( pl2W > 0 )
    plParts << QStringLiteral( "PL2 %1W" ).arg( pl2W );
  if ( pl4W > 0 )
    plParts << QStringLiteral( "PL4 %1W" ).arg( pl4W );
  if ( !plParts.isEmpty() )
    parts << plParts.join( QStringLiteral( " / " ) );

  if ( tccLimitC > 0 )
    parts << QStringLiteral( "TCC %1°C" ).arg( tccLimitC );

  const QString mode = pmscMode.trimmed().toLower();
  if ( mode == QLatin1String( "office" ) )
    parts << QStringLiteral( "Office" );
  else if ( mode == QLatin1String( "gaming" ) )
    parts << QStringLiteral( "Gaming" );
  else if ( mode == QLatin1String( "turbo" ) )
    parts << QStringLiteral( "Turbo" );
  else if ( mode == QLatin1String( "custom" ) )
    parts << QStringLiteral( "Custom" );

  return parts.join( QStringLiteral( " · " ) );
}

QString DashboardTab::formatDGpuLimitsSummary( int ctgpW, int dynamicBoostW )
{
  QStringList parts;
  if ( ctgpW > 0 )
    parts << QStringLiteral( "cTGP %1W" ).arg( ctgpW );
  if ( dynamicBoostW >= 0 )
    parts << QStringLiteral( "DB %1W" ).arg( dynamicBoostW );
  return parts.join( QStringLiteral( " / " ) );
}

void DashboardTab::onCpuLimitsChanged()
{
  if ( !m_cpuLimitsRow || !m_cpuLimitsLabel || !m_systemMonitor )
    return;
  const QString summary = formatCpuLimitsSummary(
    m_systemMonitor->cpuPl1W(),
    m_systemMonitor->cpuPl2W(),
    m_systemMonitor->cpuPl4W(),
    m_systemMonitor->cpuTccLimitC(),
    m_systemMonitor->cpuPmscMode() );
  m_cpuLimitsLabel->setText( summary );
  const bool visible = !summary.isEmpty();
  m_cpuLimitsRow->setVisible( visible );
  if ( m_cpuLimitsSpacer )
    m_cpuLimitsSpacer->setVisible( visible );
}

void DashboardTab::onDGpuLimitsChanged()
{
  if ( !m_gpuPowerLimitsLabel || !m_systemMonitor )
    return;
  const QString summary = formatDGpuLimitsSummary(
    m_systemMonitor->dGpuCtgpW(),
    m_systemMonitor->dGpuDynamicBoostW() );
  m_gpuPowerLimitsLabel->setText( summary );
  m_gpuPowerLimitsLabel->setVisible( !summary.isEmpty() );
  updateDGpuExtraRowVisibility();
}

void DashboardTab::updateDGpuExtraRowVisibility()
{
  if ( !m_dGpuExtraRow || !m_systemMonitor )
    return;
  const bool hasNvml =
    m_systemMonitor->dGpuComputeUtil() >= 0 ||
    m_systemMonitor->dGpuMemoryUtil() >= 0 ||
    m_systemMonitor->dGpuPstate() >= 0 ||
    m_systemMonitor->dGpuGrClockOffset() != std::numeric_limits<int>::min() ||
    m_systemMonitor->dGpuMemClockOffset() != std::numeric_limits<int>::min();
  const bool hasPowerLimits =
    m_systemMonitor->dGpuCtgpW() > 0 ||
    m_systemMonitor->dGpuDynamicBoostW() >= 0;
  const bool show = hasNvml || hasPowerLimits;
  if ( m_gpuNvmlMetricsWidget )
    m_gpuNvmlMetricsWidget->setVisible( hasNvml );
  if ( m_gpuPowerLimitsDivider )
    m_gpuPowerLimitsDivider->setVisible( hasNvml && hasPowerLimits );
  if ( m_gpuPowerLimitsContainer )
    m_gpuPowerLimitsContainer->setVisible( hasPowerLimits );
  m_dGpuExtraRow->setVisible( show );
  if ( m_dGpuExtraHSep )
    m_dGpuExtraHSep->setVisible( show );
  if ( show && !m_hasDGpuData )
  {
    m_hasDGpuData = true;
    updateGpuSwitchVisibility();
  }
}

void DashboardTab::onDGpuComputeUtilChanged()
{
  int val = m_systemMonitor->dGpuComputeUtil();
  m_gpuComputeUtilLabel->setText( val >= 0 ? QString::number( val ) : "--" );
  updateDGpuExtraRowVisibility();
}

void DashboardTab::onDGpuMemoryUtilChanged()
{
  int val = m_systemMonitor->dGpuMemoryUtil();
  m_gpuMemoryUtilLabel->setText( val >= 0 ? QString::number( val ) : "--" );
  updateDGpuExtraRowVisibility();
}

void DashboardTab::onDGpuPstateChanged()
{
  int val = m_systemMonitor->dGpuPstate();
  m_gpuPstateLabel->setText( val >= 0 ? QStringLiteral( "P" ) + QString::number( val ) : "--" );
  updateDGpuExtraRowVisibility();
}

void DashboardTab::onDGpuClockOffsetsChanged()
{
  int gr  = m_systemMonitor->dGpuGrClockOffset();
  int mem = m_systemMonitor->dGpuMemClockOffset();
  constexpr int kClockOffsetUnavailable = std::numeric_limits<int>::min();
  if ( gr != kClockOffsetUnavailable || mem != kClockOffsetUnavailable )
  {
    auto fmt = []( int v ) -> QString {
      return ( v >= 0 ? QStringLiteral( "+" ) : QString() ) + QString::number( v );
    };
    m_gpuClockOffsetLabel->setText(
      ( gr  != kClockOffsetUnavailable ? fmt( gr )  : "--" ) + " / " +
      ( mem != kClockOffsetUnavailable ? fmt( mem ) : "--" ) );
  }
  else
    m_gpuClockOffsetLabel->setText( "--" );
  updateDGpuExtraRowVisibility();
}

void DashboardTab::setWaterCoolerEnabled( bool enabled )
{
  m_waterCoolerEnableOp.reset();
  if ( !m_waterCoolerEnableCheckBox )
    return;
  {
    const QSignalBlocker blocked( m_waterCoolerEnableCheckBox );
    m_waterCoolerEnableCheckBox->setChecked( enabled );
  }
  updateWaterCoolerPolling();
  refreshWaterCoolerStatus( true );
}

void DashboardTab::setWaterCoolerEnableBusy( bool busy )
{
  m_wcEnableBusy = busy;
  if ( busy )
    m_waterCoolerEnableOp.invalidateReads();
  if ( m_waterCoolerEnableCheckBox )
    m_waterCoolerEnableCheckBox->setEnabled(
      !readOnlyPreview && ( !m_uccdClient || m_uccdClient->isConnected() ) && !m_wcEnableBusy );
}

void DashboardTab::updateActiveProfileLabel()
{
  if ( !m_activeProfileLabel )
    return;
  QString name;
  if ( m_profileManager && ( !m_uccdClient || m_uccdClient->isConnected() ) )
    name = m_profileManager->activeProfileName();
  m_activeProfileLabel->setText( name.isEmpty() ? QStringLiteral( "—" ) : name );
}

void DashboardTab::onConnectionStatusChanged( bool connected )
{
  m_wcFanWriteOp.reset();
  m_wcPumpWriteOp.reset();
  m_wcEnableBusy = false;
  m_waterCoolerEnableOp.reset();
  m_waterCoolerReadOp.reset();
  m_driverHealthOp.reset();

  if ( !connected )
  {
    if ( m_activeProfileLabel )
      m_activeProfileLabel->setText( QStringLiteral( "—" ) );
    updateWaterCoolerPolling();
    if ( m_driverHealthTimer )
      m_driverHealthTimer->stop();
    setDriverHealth( unavailableDriverHealth() );
    m_waterCoolerConnected = false;

    if ( m_waterCoolerSupported )
    {
      if ( m_waterCoolerEnableCheckBox )
        m_waterCoolerEnableCheckBox->setEnabled( false );
      if ( m_waterCoolerFanSelector )
        m_waterCoolerFanSelector->setEnabled( false );
      if ( m_waterCoolerPumpSelector )
        m_waterCoolerPumpSelector->setEnabled( false );
      if ( m_waterCoolerGrid )
      {
        for ( int i = 0; i < m_waterCoolerGrid->count(); ++i )
        {
          if ( QWidget *w = m_waterCoolerGrid->itemAt( i )->widget() )
            w->setVisible( false );
        }
      }
      if ( m_waterCoolerStatusLabel )
        m_waterCoolerStatusLabel->setText( QStringLiteral( "Disconnected" ) );
      m_lastEmittedWaterCoolerStatus = QStringLiteral( "Disconnected" );
      emit waterCoolerStatusChanged( QStringLiteral( "Water Cooler: Disconnected" ) );
    }
    return;
  }

  updateActiveProfileLabel();

  if ( m_waterCoolerEnableCheckBox )
    m_waterCoolerEnableCheckBox->setEnabled( !readOnlyPreview && !m_wcEnableBusy );
  if ( readOnlyPreview )
  {
    if ( m_waterCoolerFanSelector )
      m_waterCoolerFanSelector->setEnabled( true );
    if ( m_waterCoolerPumpSelector )
      m_waterCoolerPumpSelector->setEnabled( true );
  }
  const bool daemonAvailable = ( !m_uccdClient || m_uccdClient->isConnected() );
  const bool minimized = ( window() && window()->isMinimized() );
  if ( daemonAvailable && isVisible() && !minimized && m_driverHealthTimer && !m_driverHealthTimer->isActive() )
    m_driverHealthTimer->start( 5000 );
  refreshDriverHealth();
  if ( daemonAvailable && m_waterCoolerSupported )
  {
    updateWaterCoolerPolling();
    const quint64 gen = m_waterCoolerEnableOp.beginRead();
    readUccdAsync( this, QStringLiteral( "IsWaterCoolerEnabled" ), {}, [this, gen]( std::optional< QVariant > value ) {
      if ( !m_waterCoolerEnableOp.isCurrentRead( gen ) || m_wcEnableBusy || !m_waterCoolerSupported ||
           ( m_uccdClient && !m_uccdClient->isConnected() ) )
        return;
      if ( value )
      {
        const bool wcEnabled = value->toBool();
        setWaterCoolerEnabled( wcEnabled );
        emit waterCoolerEnableSynced( wcEnabled );
      }
      else
        refreshWaterCoolerStatus( true );
    } );
  }
}

void DashboardTab::switchGpuView( bool showIGpu )
{
  m_showingIGpu = showIGpu;
  m_dGpuGaugeContainer->setVisible( !showIGpu );
  m_iGpuGaugeContainer->setVisible( showIGpu );
  m_gpuToggleButton->setText( showIGpu ? "Show dGPU" : "Show iGPU" );

  // Update header to reflect which GPU is being shown
  if ( m_gpuHeaderLabel )
  {
    const QString headerText = showIGpu
      ? ( m_iGpuModel.isEmpty() ? QStringLiteral( "Integrated GPU" ) : m_iGpuModel )
      : ( m_dGpuModel.isEmpty() ? QStringLiteral( "Discrete GPU" )   : m_dGpuModel );
    m_gpuHeaderLabel->setText( headerText );
  }
}

void DashboardTab::updateGpuSwitchVisibility()
{
  // Show the toggle button only when both dGPU and iGPU data is available
  const bool bothAvailable = m_hasDGpuData && m_hasIGpuData;
  m_gpuToggleButton->setVisible( bothAvailable );

  // If only iGPU data exists (no dGPU), automatically show iGPU view
  if ( m_hasIGpuData && !m_hasDGpuData )
    switchGpuView( true );
}

}
