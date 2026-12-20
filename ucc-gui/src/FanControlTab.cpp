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

#include "FanControlTab.hpp"
#include <QGridLayout>
#include "PreviewMode.hpp"
#include "FluentToggle.hpp"
#include "FluentTheme.hpp"

#include <QTabBar>
#include <QHBoxLayout>
#include <QLineEdit>
#include <QScrollArea>
#include <QColorDialog>
#include <QPointer>
#include <QMainWindow>
#include <QStatusBar>
#include "AsyncRead.hpp"
#include <QSignalBlocker>
#include <QJsonDocument>
#include <QJsonObject>
#include <cmath>

namespace ucc
{

FanControlTab::FanControlTab( UccdClient *client,
                              ProfileManager *profileManager,
                              bool waterCoolerSupported,
                              QWidget *parent )
  : QWidget( parent )
  , m_uccdClient( client )
  , m_profileManager( profileManager )
  , m_waterCoolerSupported( waterCoolerSupported )
{
  // Water cooler polling timer (uses shared UccdClient / AsyncRead instead of a standalone QDBusInterface)
  m_waterCoolerPollTimer = new QTimer( this );
  connect(m_waterCoolerPollTimer, &QTimer::timeout, this, &FanControlTab::pollWaterCoolerStatus);
  // Don't start timer immediately - wait for water cooler to be supported and enabled

  setupUI();
  connectSignals();
}

FanControlTab::~FanControlTab() {
  // Child controls can emit while QWidget tears them down, after our vtable is gone.
  for(auto *child:findChildren<QObject*>()) QObject::disconnect(child,nullptr,this,nullptr);
}

void FanControlTab::showEvent( QShowEvent *event )
{
  QWidget::showEvent( event );
  updateWaterCoolerPolling();
  pollWaterCoolerStatus();
}

void FanControlTab::hideEvent( QHideEvent *event )
{
  QWidget::hideEvent( event );
  if ( m_waterCoolerPollTimer )
    m_waterCoolerPollTimer->stop();
}

void FanControlTab::pollWaterCoolerStatus()
{
  if (!m_waterCoolerSupported || !isVisible() || !isWaterCoolerSubTabActive() || (window() && window()->isMinimized()) || !isWaterCoolerEnabled() || (m_uccdClient && !m_uccdClient->isConnected()) || m_waterCoolerReadOp.busy || m_wcPumpOp.busy || m_wcFanOp.busy) return;
  const quint64 gen = m_waterCoolerReadOp.begin();
  const quint64 startLedGen = m_wcLedOp.gen;
  static const QStringList kWcPollMethods = {
    QStringLiteral("GetWaterCoolerConnected"),
    QStringLiteral("GetWaterCoolerPumpLevel"),
    QStringLiteral("GetWaterCoolerFanSpeed"),
    QStringLiteral("GetSettingsJSON")
  };
  readUccdBatch(this, kWcPollMethods,
    [this, gen, startLedGen](const QVariantMap &values) {
      if (!m_waterCoolerReadOp.isCurrent(gen)) return;
      m_waterCoolerReadOp.finish(gen);
      if (!m_waterCoolerSupported || !isVisible() || (window() && window()->isMinimized()) || !isWaterCoolerEnabled() ||
          (m_uccdClient && !m_uccdClient->isConnected()) || m_wcPumpOp.busy || m_wcFanOp.busy || !values.contains("GetWaterCoolerConnected")) return;
      // Hydrate persisted waterCoolerLed settings whenever no LED mutation raced with this poll.
      if (!m_wcLedOp.busy && m_wcLedOp.gen == startLedGen && values.contains("GetSettingsJSON")) {
        const QJsonDocument doc = QJsonDocument::fromJson(values.value("GetSettingsJSON").toString().toUtf8());
        const QJsonValue ledVal = doc.isObject() ? doc.object().value(QStringLiteral("waterCoolerLed")) : QJsonValue();
        if (ledVal.isObject()) {
          const QJsonObject led = ledVal.toObject();
          const auto validIntRange = [](const QJsonValue &v, int lo, int hi, int &out) -> bool {
            if (!v.isDouble()) return false;
            const double d = v.toDouble();
            if (!std::isfinite(d) || std::floor(d) != d || d < lo || d > hi) return false;
            out = static_cast<int>(d);
            return true;
          };
          int r = 0, g = 0, b = 0, modeInt = 0;
          const bool hasRgb = validIntRange(led.value(QStringLiteral("red")), 0, 255, r)
                           && validIntRange(led.value(QStringLiteral("green")), 0, 255, g)
                           && validIntRange(led.value(QStringLiteral("blue")), 0, 255, b);
          const bool hasMode = validIntRange(led.value(QStringLiteral("ledMode")), 0, 3, modeInt);
          const bool isOff = led.value(QStringLiteral("off")).isBool() && led.value(QStringLiteral("off")).toBool();
          if (isOff || (hasRgb && hasMode)) {
            const bool ledEnabled = !isOff;
            if (hasRgb) {
              const bool rgbChanged = (r != m_currentRed || g != m_currentGreen || b != m_currentBlue);
              m_currentRed = r;
              m_currentGreen = g;
              m_currentBlue = b;
              if (m_colorPickerButton && (rgbChanged || m_colorPickerButton->styleSheet().isEmpty())) {
                const QString style =
                  QStringLiteral("QPushButton { border-left: 4px solid rgb(%1, %2, %3); }").arg(r).arg(g).arg(b);
                if (m_colorPickerButton->styleSheet() != style) {
                  m_colorPickerButton->setStyleSheet(style);
                }
              }
            }
            if (hasMode && m_ledModeCombo && !m_ledModeCombo->hasFocus()) {
              // F-18: RGBState::Temperature maps to D-Bus mode 0 (Static); preserve the
              // user's Temperature selection when daemon reports mode 0 on poll.
              const bool keepTemperatureUiMode =
                modeInt == static_cast<int>(RGBState::Static)
                && m_ledModeCombo->currentData().toInt() == static_cast<int>(RGBState::Temperature);
              if (!keepTemperatureUiMode) {
                const int modeIdx = m_ledModeCombo->findData(QVariant::fromValue(static_cast<RGBState>(modeInt)));
                if (modeIdx >= 0) {
                  const QSignalBlocker blocked(m_ledModeCombo);
                  m_ledModeCombo->setCurrentIndex(modeIdx);
                  m_lastAppliedLedModeIndex = modeIdx;
                }
              }
            }
            if (m_ledOnOffCheckBox && !m_ledOnOffCheckBox->hasFocus()) {
              const QSignalBlocker blocked(m_ledOnOffCheckBox);
              m_ledOnOffCheckBox->setChecked(ledEnabled);
              m_lastAppliedLedEnabled = ledEnabled;
            }
            updateColorButtonState();
          }
        }
      }
      if (!values.value("GetWaterCoolerConnected").toBool()) { onDisconnected(); return; }
      onConnected();
      // Reflect the running cooler; never send commands while hydrating the UI.
      if (!m_wcPumpOp.busy && values.contains("GetWaterCoolerPumpLevel") && !m_pumpVoltageCombo->hasFocus()) {
        const QVariant pumpVar = values.value("GetWaterCoolerPumpLevel");
        bool pumpOk = false;
        const int pumpCode = (pumpVar.typeId() != QMetaType::Bool) ? pumpVar.toInt(&pumpOk) : -1;
        if (pumpOk && (pumpCode == 0 || pumpCode == 2 || pumpCode == 3 || pumpCode == 4)) {
          const int index = m_pumpVoltageCombo->findData(pumpCode);
          if (index >= 0) {
            const QSignalBlocker blocked(m_pumpVoltageCombo);
            m_pumpVoltageCombo->setCurrentIndex(index);
            m_lastAppliedPumpIndex = index;
          }
        }
      }
      const QVariant fanVar = values.value("GetWaterCoolerFanSpeed");
      bool fanOk = false;
      const int speed = (fanVar.typeId() != QMetaType::Bool) ? fanVar.toInt(&fanOk) : -1;
      if (!m_wcFanOp.busy && fanOk && speed >= 0 && speed <= 100 && !m_fanSpeedSlider->isSliderDown() && !m_fanSpeedSlider->hasFocus()) {
        const QSignalBlocker blocked(m_fanSpeedSlider);
        m_fanSpeedSlider->setValue(speed);
        m_lastAppliedFanSpeed = speed;
      }
    });
}

// UI construction

void FanControlTab::setupUI()
{
  QVBoxLayout *mainLayout = new QVBoxLayout( this );
  mainLayout->setContentsMargins( 0, 0, 0, 0 );
  mainLayout->setSpacing(16);

  // Top bar: fan profile selection
  QHBoxLayout *selectLayout = new QHBoxLayout();
  m_fanProfileCombo = new QComboBox();
  m_fanProfileCombo->setEditable( true );
  m_fanProfileCombo->setInsertPolicy( QComboBox::NoInsert );
  m_fanProfileCombo->setSizeAdjustPolicy( QComboBox::AdjustToMinimumContentsLengthWithIcon );
  m_fanProfileCombo->setMinimumContentsLength( 10 );

  if ( m_profileManager )
  {
    for ( const auto &v : m_profileManager->builtinFanProfilesData() )
    {
      QJsonObject o = v.toObject();
      QString id = o["id"].toString();
      QString name = o["name"].toString();
      m_fanProfileCombo->addItem( name, id );
      m_builtinFanProfiles.append( id );
    }

    for ( const auto &v : m_profileManager->customFanProfilesData() )
    {
      QJsonObject o = v.toObject();
      QString id = o["id"].toString();
      QString name = o["name"].toString();
      if ( !m_builtinFanProfiles.contains( id ) )
        m_fanProfileCombo->addItem( name, id );
    }
  }

  m_applyFanProfilesButton = new QPushButton( "Apply" );
  m_applyFanProfilesButton->setMaximumWidth( 80 );
  m_applyFanProfilesButton->setEnabled( false );

  m_saveFanProfilesButton = new QPushButton( "Save" );
  m_saveFanProfilesButton->setProperty("primary",true);
  m_saveFanProfilesButton->setMaximumWidth( 80 );
  m_saveFanProfilesButton->setEnabled( false );

  m_copyFanProfileButton = new QPushButton( "Copy" );
  m_copyFanProfileButton->setMinimumWidth( 80 );
  m_copyFanProfileButton->setEnabled( false );

  m_removeFanProfileButton = new QPushButton( "Remove" );
  m_removeFanProfileButton->setMinimumWidth( 90 );
  m_removeFanProfileButton->setEnabled( false );

  selectLayout->addWidget( m_fanProfileCombo, 1 );
  selectLayout->addWidget( m_applyFanProfilesButton );
  selectLayout->addWidget( m_saveFanProfilesButton );
  selectLayout->addWidget( m_copyFanProfileButton );
  selectLayout->addWidget( m_removeFanProfileButton );
  mainLayout->addLayout( selectLayout );

  // Sub-tabs
  QTabWidget *subTabs = new QTabWidget();
  m_subTabs = subTabs;
  subTabs->setObjectName("coolingPages");
  subTabs->tabBar()->hide();
  subTabs->setStyleSheet(
    "QTabWidget::pane { border: none; }"
    "QTabBar::tab { padding: 6px 18px; }" );

  // Sub-tab 1: System (CPU / GPU)
  {
    QWidget *systemWidget = new QWidget();
    QScrollArea *scroll = new QScrollArea();
    scroll->setWidgetResizable( true );
    QVBoxLayout *layout = new QVBoxLayout( systemWidget );
    layout->setContentsMargins(0,0,0,0);
    layout->setSpacing(16);

    QVBoxLayout *cpuLayout = new QVBoxLayout();
    cpuLayout->setSpacing( 0 );
    m_cpuFanCurveEditor = new FanCurveEditorWidget();
    m_cpuFanCurveEditor->setMinNonZeroDuty( 25.0 );
    m_cpuFanCurveEditor->setTitle( tr( "CPU Fan Curve" ) );
    auto *cpuCard=FluentTheme::createCard();cpuCard->setLayout(cpuLayout);cpuLayout->setContentsMargins(12,12,12,12);cpuLayout->addWidget(m_cpuFanCurveEditor);
    layout->addWidget(cpuCard);

    QVBoxLayout *gpuLayout = new QVBoxLayout();
    gpuLayout->setSpacing( 0 );
    m_gpuFanCurveEditor = new FanCurveEditorWidget();
    m_gpuFanCurveEditor->setMinNonZeroDuty( 25.0 );
    m_gpuFanCurveEditor->setTitle( tr( "GPU Fan Curve" ) );
    auto *gpuCard=FluentTheme::createCard();gpuCard->setLayout(gpuLayout);gpuLayout->setContentsMargins(12,12,12,12);gpuLayout->addWidget(m_gpuFanCurveEditor);
    layout->addWidget(gpuCard);

    scroll->setWidget( systemWidget );
    subTabs->addTab( scroll, "System (CPU / GPU)" );
  }

  // Sub-tab 2: Water Cooler (always created; visibility controlled via setTabVisible)
  {
    QWidget *wcWidget = new QWidget();
    QScrollArea *scroll = new QScrollArea();
    scroll->setWidgetResizable( true );
    QVBoxLayout *layout = new QVBoxLayout( wcWidget );
    layout->setContentsMargins(0,0,0,0);
    layout->setSpacing(16);

    // Water cooler hardware controls
    m_waterCoolerEnableCheckBox = new FluentToggle( "" );
    m_waterCoolerEnableCheckBox->setFixedWidth(46);
    m_waterCoolerEnableCheckBox->setAccessibleName("Water cooler enabled");
    m_waterCoolerEnableCheckBox->setChecked( ucc::WATER_COOLER_INITIAL_STATE );
    m_waterCoolerEnableCheckBox->setToolTip( tr( "When enabled the daemon will scan for water cooler devices" ) );
    const bool daemonAvailable = ( !m_uccdClient || m_uccdClient->isConnected() );
    m_waterCoolerEnableCheckBox->setEnabled( !readOnlyPreview && daemonAvailable );

    QLabel *pumpVoltageLabel = new QLabel( "Pump Voltage:" );
    m_pumpVoltageCombo = new QComboBox();
    m_pumpVoltageCombo->addItem( "Off", static_cast<int>( PumpVoltage::Off ) );
    m_pumpVoltageCombo->addItem( "7V",  static_cast<int>( PumpVoltage::V7  ) );
    m_pumpVoltageCombo->addItem( "8V",  static_cast<int>( PumpVoltage::V8  ) );
    m_pumpVoltageCombo->addItem( "11V", static_cast<int>( PumpVoltage::V11 ) );

    // 12V option is intentionally omitted for safety of the pump.
    m_pumpVoltageCombo->setCurrentIndex( 0 );
    m_pumpVoltageCombo->setEnabled( false );
    m_pumpVoltageCombo->setMaximumWidth( 70 );

    QLabel *fanSpeedLabel = new QLabel( "Fan Speed:" );
    m_fanSpeedSlider = new QSlider( Qt::Horizontal );
    m_fanSpeedSlider->setTracking( false );
    m_fanSpeedSlider->setMinimum( 0 );
    m_fanSpeedSlider->setMaximum( 100 );
    m_fanSpeedSlider->setValue( 0 );
    m_fanSpeedSlider->setEnabled( false );

    m_ledOnOffCheckBox = new QCheckBox( "LED" );
    m_ledOnOffCheckBox->setChecked( true );
    m_ledOnOffCheckBox->setEnabled( !readOnlyPreview && daemonAvailable );
    m_ledOnOffCheckBox->setLayoutDirection( Qt::RightToLeft );

    m_colorPickerButton = new QPushButton( "Choose Color" );
    m_colorPickerButton->setEnabled( false );

    QLabel *ledModeLabel = new QLabel( "Mode:" );
    m_ledModeCombo = new QComboBox();
    m_ledModeCombo->addItem( "Static",        QVariant::fromValue( RGBState::Static ) );
    m_ledModeCombo->addItem( "Breathe",       QVariant::fromValue( RGBState::Breathe ) );
    m_ledModeCombo->addItem( "Colorful",      QVariant::fromValue( RGBState::Colorful ) );
    m_ledModeCombo->addItem( "Breathe Color", QVariant::fromValue( RGBState::BreatheColor ) );
    m_ledModeCombo->addItem( "Temperature",   QVariant::fromValue( RGBState::Temperature ) );
    m_ledModeCombo->setCurrentIndex( 0 );
    m_ledModeCombo->setEnabled( !readOnlyPreview && daemonAvailable );

    // Set initial color button state
    updateColorButtonState();

    auto *waterCoolerWidget=FluentTheme::createCard();
    auto *controls=new QGridLayout(waterCoolerWidget);controls->setContentsMargins(16,16,16,16);controls->setHorizontalSpacing(12);controls->setVerticalSpacing(14);
    auto *heading=new QLabel("Cooling controls");heading->setObjectName("cardTitle");controls->addWidget(heading,0,0,1,4);
    controls->addWidget(new QLabel("Water cooler"),1,0);controls->addWidget(m_waterCoolerEnableCheckBox,1,1,Qt::AlignLeft);
    controls->addWidget(fanSpeedLabel,1,2);controls->addWidget(m_fanSpeedSlider,1,3);
    controls->addWidget(pumpVoltageLabel,2,0);controls->addWidget(m_pumpVoltageCombo,2,1,Qt::AlignLeft);
    controls->addWidget(m_ledOnOffCheckBox,2,2);
    m_ledModeCombo->setSizeAdjustPolicy(QComboBox::AdjustToMinimumContentsLengthWithIcon);
    m_ledModeCombo->setMinimumContentsLength(7);
    m_ledModeCombo->setSizePolicy(QSizePolicy::Expanding,QSizePolicy::Fixed);
    auto *lighting=new QHBoxLayout;lighting->setSpacing(8);lighting->addWidget(ledModeLabel);lighting->addWidget(m_ledModeCombo,1);lighting->addWidget(m_colorPickerButton);
    controls->addLayout(lighting,2,3);controls->setColumnStretch(3,1);
    layout->addWidget(waterCoolerWidget);

    // Water cooler fan curve editor
    QVBoxLayout *wcFanLayout = new QVBoxLayout();
    wcFanLayout->setSpacing( 0 );
    m_waterCoolerFanCurveEditor = new FanCurveEditorWidget();
    m_waterCoolerFanCurveEditor->setTitle( tr( "Water Cooler Fan Curve" ) );
    wcFanLayout->addWidget( m_waterCoolerFanCurveEditor );
    auto *wcFanCard=FluentTheme::createCard();wcFanCard->setLayout(wcFanLayout);wcFanLayout->setContentsMargins(12,12,12,12);layout->addWidget(wcFanCard);

    // Pump voltage curve editor
    QVBoxLayout *pumpLayout = new QVBoxLayout();
    pumpLayout->setSpacing( 0 );
    m_pumpCurveEditor = new PumpCurveEditorWidget();
    m_pumpCurveEditor->setTitle( tr( "Pump Voltage Curve" ) );
    pumpLayout->addWidget( m_pumpCurveEditor );
    auto *pumpCard=FluentTheme::createCard();pumpCard->setLayout(pumpLayout);pumpLayout->setContentsMargins(12,12,12,12);layout->addWidget(pumpCard);

    scroll->setWidget( wcWidget );
    subTabs->addTab( scroll, "Water Cooler" );
    subTabs->setTabVisible( 1, m_waterCoolerSupported );
  }

  mainLayout->addWidget( subTabs );
  connect( subTabs, &QTabWidget::currentChanged, this, [this]( int index ) {
    updateWaterCoolerPolling();
    if ( index == 1 )
      pollWaterCoolerStatus();
  } );
}

// Signal wiring

void FanControlTab::connectSignals()
{
  // Fan profile combo - use index-based signal to avoid rename keystrokes triggering profile load
  connect( m_fanProfileCombo, QOverload< int >::of( &QComboBox::currentIndexChanged ),
           this, [this]( int index ) {
    if ( index >= 0 )
      emit fanProfileChanged( m_fanProfileCombo->itemData( index ).toString() );
  } );

  // Fan profile combo rename handling
  connect( m_fanProfileCombo->lineEdit(), &QLineEdit::editingFinished,
           this, &FanControlTab::onFanProfileComboRenamed );

  // Curve editors -> signals
  connect( m_pumpCurveEditor, &PumpCurveEditorWidget::pointsChanged,
           this, &FanControlTab::pumpPointsChanged );

  // Action buttons -> signals
  connect( m_applyFanProfilesButton, &QPushButton::clicked,
           this, &FanControlTab::applyRequested );
  connect( m_saveFanProfilesButton, &QPushButton::clicked,
           this, &FanControlTab::saveRequested );
  connect( m_copyFanProfileButton, &QPushButton::clicked,
           this, &FanControlTab::copyRequested );
  connect( m_removeFanProfileButton, &QPushButton::clicked,
           this, &FanControlTab::removeRequested );

  // Water cooler hardware controls
  connect( m_waterCoolerEnableCheckBox, &QCheckBox::toggled,
           this, &FanControlTab::onWaterCoolerEnableToggled );
  connect( m_pumpVoltageCombo, QOverload< int >::of( &QComboBox::currentIndexChanged ),
           this, &FanControlTab::onPumpVoltageChanged );
  connect( m_fanSpeedSlider, &QSlider::valueChanged,
           this, &FanControlTab::onFanSpeedChanged );
  connect( m_ledOnOffCheckBox, &QCheckBox::toggled,
           this, &FanControlTab::onLEDOnOffChanged );
  connect( m_colorPickerButton, &QPushButton::clicked,
           this, &FanControlTab::onColorPickerClicked );
  connect( m_ledModeCombo, QOverload< int >::of( &QComboBox::currentIndexChanged ),
           this, &FanControlTab::onLEDModeChanged );

  if ( m_uccdClient )
  {
    connect( m_uccdClient, &UccdClient::connectionStatusChanged,
             this, &FanControlTab::onConnectionStatusChanged );
  }

  // Initialize water cooler polling based on initial enabled state
  updateWaterCoolerPolling();
}

// Public helpers

namespace {
bool customFanHasWaterCoolerCurves( const QJsonObject &entry )
{
  QJsonObject obj = entry;
  const QJsonValue jsonVal = entry.value( "json" );
  if ( jsonVal.isObject() )
    obj = jsonVal.toObject();
  else if ( jsonVal.isString() ) {
    const auto doc = QJsonDocument::fromJson( jsonVal.toString().toUtf8() );
    if ( doc.isObject() )
      obj = doc.object();
  }
  return !obj.value( "tableWaterCoolerFan" ).toArray().isEmpty()
      || !obj.value( "waterCoolerFan" ).toArray().isEmpty()
      || !obj.value( "tablePump" ).toArray().isEmpty()
      || !obj.value( "pump" ).toArray().isEmpty();
}
} // namespace

void FanControlTab::setWaterCoolerSupported( bool supported )
{
  m_waterCoolerSupported = supported;
  if ( auto *subTabs = findChild< QTabWidget * >( QStringLiteral( "coolingPages" ) );
       subTabs && subTabs->count() > 1 )
  {
    subTabs->setTabVisible( 1, supported );
    if ( !supported && subTabs->currentIndex() == 1 )
      subTabs->setCurrentIndex( 0 );
  }
  updateWaterCoolerPolling();
}

void FanControlTab::setWaterCoolerMode( bool wcMode )
{
  if ( m_waterCoolerMode == wcMode )
    return;
  m_waterCoolerMode = wcMode;
  if ( !m_fanProfileCombo )
    return;
  const QString prevId = m_fanProfileCombo->currentData().toString();
  {
    const QSignalBlocker blocked( m_fanProfileCombo );
    reloadFanProfiles();
  }
  const QString newId = m_fanProfileCombo->currentData().toString();
  if ( !newId.isEmpty() && newId != prevId )
    emit fanProfileChanged( newId );
  updateButtonStates( m_uccdClient && m_uccdClient->isConnected() );
}

void FanControlTab::reloadFanProfiles()
{
  if ( !m_profileManager || !m_fanProfileCombo )
    return;

  const QSignalBlocker comboBlocker( m_fanProfileCombo );
  QString prevId = m_fanProfileCombo->currentData().toString();
  m_fanProfileCombo->clear();
  m_builtinFanProfiles.clear();

  const auto builtins = m_profileManager->builtinFanProfilesData();
  QString defaultWcBuiltinId;
  for ( const auto &v : builtins )
  {
    QJsonObject o = v.toObject();
    QString id = o["id"].toString();
    m_builtinFanProfiles.append( id );
    if ( id == QStringLiteral("fan-balanced") )
      defaultWcBuiltinId = id;
  }
  if ( defaultWcBuiltinId.isEmpty() && !m_builtinFanProfiles.isEmpty() )
    defaultWcBuiltinId = m_builtinFanProfiles.first();

  for ( const auto &v : builtins )
  {
    QJsonObject o = v.toObject();
    QString id = o["id"].toString();
    QString name = o["name"].toString();
    if ( !m_waterCoolerMode || id == defaultWcBuiltinId )
      m_fanProfileCombo->addItem( name, id );
  }

  for ( const auto &v : m_profileManager->customFanProfilesData() )
  {
    QJsonObject o = v.toObject();
    QString id = o["id"].toString();
    QString name = o["name"].toString();
    if ( m_builtinFanProfiles.contains( id ) )
      continue;
    if ( m_waterCoolerMode && !customFanHasWaterCoolerCurves( o ) )
      continue;
    m_fanProfileCombo->addItem( name, id );
  }

  // Restore selection by ID when still visible in the active mode
  if ( !prevId.isEmpty() )
  {
    const int idx = m_fanProfileCombo->findData( prevId );
    if ( idx >= 0 )
    {
      m_fanProfileCombo->setCurrentIndex( idx );
      return;
    }
  }
  if ( m_waterCoolerMode )
  {
    // Prefer the first custom water-cooler profile if available, otherwise the single built-in default
    for ( int i = 0; i < m_fanProfileCombo->count(); ++i )
    {
      if ( !m_builtinFanProfiles.contains( m_fanProfileCombo->itemData( i ).toString() ) )
      { m_fanProfileCombo->setCurrentIndex( i ); return; }
    }
  }
  if ( m_fanProfileCombo->count() > 0 )
    m_fanProfileCombo->setCurrentIndex( 0 );
}

void FanControlTab::updateButtonStates( bool uccdConnected )
{
  const QString id = m_fanProfileCombo ? m_fanProfileCombo->currentData().toString() : QString();
  const bool isCustom = ( !id.isEmpty() && !m_builtinFanProfiles.contains( id ) );
  const bool busy = m_renameOp.busy || m_mutationBusy;

  if ( m_applyFanProfilesButton )   m_applyFanProfilesButton->setEnabled( uccdConnected && !readOnlyPreview );
  if ( m_saveFanProfilesButton )    m_saveFanProfilesButton->setEnabled( isCustom && uccdConnected && !readOnlyPreview && !busy );
  if ( m_copyFanProfileButton )     m_copyFanProfileButton->setEnabled( !id.isEmpty() && uccdConnected && !readOnlyPreview && !busy );
  if ( m_removeFanProfileButton )   m_removeFanProfileButton->setEnabled( isCustom && uccdConnected && !readOnlyPreview && !busy );

  // Only allow renaming custom fan profiles
  if ( m_fanProfileCombo && m_fanProfileCombo->lineEdit() )
    m_fanProfileCombo->lineEdit()->setReadOnly( !isCustom || !uccdConnected || readOnlyPreview || busy );
}

void FanControlTab::setMutationBusy( bool busy )
{
  if ( m_mutationBusy == busy )
    return;
  m_mutationBusy = busy;
  updateButtonStates( m_uccdClient && m_uccdClient->isConnected() );
}

void FanControlTab::setEditorsEditable( bool editable )
{
  const bool canEdit = editable && !readOnlyPreview;
  if ( m_cpuFanCurveEditor )             m_cpuFanCurveEditor->setEditable( canEdit );
  if ( m_gpuFanCurveEditor )             m_gpuFanCurveEditor->setEditable( canEdit );
  if ( m_waterCoolerFanCurveEditor )     m_waterCoolerFanCurveEditor->setEditable( canEdit );
  if ( m_pumpCurveEditor )               m_pumpCurveEditor->setEditable( canEdit );
}

void FanControlTab::onFanProfileComboRenamed()
{
  if ( m_renameOp.busy || m_mutationBusy ) {
    if ( m_fanProfileCombo && m_fanProfileCombo->currentIndex() >= 0 )
      m_fanProfileCombo->setEditText( m_fanProfileCombo->itemText( m_fanProfileCombo->currentIndex() ) );
    return;
  }
  if ( !m_profileManager || !m_fanProfileCombo || !m_fanProfileCombo->lineEdit() ) return;

  int idx = m_fanProfileCombo->currentIndex();
  if ( idx < 0 ) return;

  if ( readOnlyPreview || ( m_uccdClient && !m_uccdClient->isConnected() ) ) {
    m_fanProfileCombo->setEditText( m_fanProfileCombo->itemText( idx ) );
    return;
  }

  QString fanProfileId = m_fanProfileCombo->itemData( idx ).toString();
  QString oldName = m_fanProfileCombo->itemText( idx );
  QString newName = m_fanProfileCombo->currentText().trimmed();

  if ( newName.isEmpty() || newName == oldName ) {
    m_fanProfileCombo->setEditText( oldName );
    return;
  }

  // Cannot rename built-in profiles
  if ( m_builtinFanProfiles.contains( fanProfileId ) ) {
    m_fanProfileCombo->setEditText( oldName );
    return;
  }

  const quint64 gen = m_renameOp.begin();
  updateButtonStates( !m_uccdClient || m_uccdClient->isConnected() );
  emit renameBusyChanged( true );

  m_profileManager->renameFanProfileAsync( fanProfileId, newName, this,
    [this, fanProfileId, oldName, newName, gen]( bool ok, const QString &err ) {
      if ( !m_renameOp.isCurrent( gen ) ) return;
      m_renameOp.finish( gen );
      if ( !m_fanProfileCombo ) {
        emit renameBusyChanged( false );
        return;
      }
      const bool uccdConnected = ( !m_uccdClient || m_uccdClient->isConnected() );
      updateButtonStates( uccdConnected );
      emit renameBusyChanged( false );
      if ( ok ) {
        int curIdx = m_fanProfileCombo->findData( fanProfileId );
        if ( curIdx >= 0 )
          m_fanProfileCombo->setItemText( curIdx, newName );
        emit fanProfileRenamed( oldName, newName );

        // Find the parent MainWindow to update the status bar
        if ( auto *mw = qobject_cast< QMainWindow * >( window() ) )
        {
          if ( auto *sb = mw->statusBar() )
            sb->showMessage( QString("Fan profile renamed from '%1' to '%2'").arg( oldName, newName ) );
        }
      } else {
        if ( m_fanProfileCombo->currentData().toString() == fanProfileId )
          m_fanProfileCombo->setEditText( oldName );
        if ( auto *mw = qobject_cast< QMainWindow * >( window() ) )
        {
          if ( auto *sb = mw->statusBar() )
          {
            const QString msg = err.isEmpty()
              ? QStringLiteral( "Failed to rename fan profile '%1'" ).arg( oldName )
              : QStringLiteral( "Failed to rename fan profile '%1': %2" ).arg( oldName, err );
            sb->showMessage( msg, 5000 );
          }
        }
      }
    } );
}

void FanControlTab::setWaterCoolerEnabled( bool enabled )
{
  const bool wasBusy = m_wcEnableOp.busy;
  m_wcEnableOp.reset();
  m_lastAppliedWcEnabled = enabled;
  const bool daemonAvailable = ( !m_uccdClient || m_uccdClient->isConnected() );
  if ( m_waterCoolerEnableCheckBox )
  {
    const QSignalBlocker blocked( m_waterCoolerEnableCheckBox );
    m_waterCoolerEnableCheckBox->setChecked( enabled );
    m_waterCoolerEnableCheckBox->setEnabled( !readOnlyPreview && daemonAvailable );
  }
  if ( wasBusy )
    emit waterCoolerEnableBusyChanged( false );

  // Update polling and manual control state when programmatically setting enabled state
  updateWaterCoolerPolling();
  updateManualControlState();

  // NOTE: Do NOT call EnableWaterCooler on D-Bus here.
  // This method is called during profile loading to update the UI checkbox.
  // Calling EnableWaterCooler would restart BLE scanning (destroying any
  // active connection) or disconnect the water cooler, causing the
  // connected -> disconnected -> reconnecting oscillation on GUI startup.
  // The D-Bus call only happens via onWaterCoolerEnableToggled() when the
  // user explicitly toggles the checkbox.
}

void FanControlTab::sendWaterCoolerEnable( bool enabled )
{
  if ( readOnlyPreview ) return;
  if ( m_waterCoolerEnableCheckBox && m_waterCoolerEnableCheckBox->isChecked() != enabled )
  {
    const QSignalBlocker blocked( m_waterCoolerEnableCheckBox );
    m_waterCoolerEnableCheckBox->setChecked( enabled );
  }
  onWaterCoolerEnableToggled( enabled );
}

bool FanControlTab::isWaterCoolerEnabled() const
{
  return m_waterCoolerEnableCheckBox ? m_waterCoolerEnableCheckBox->isChecked() : true;
}

int FanControlTab::dbusLedModeForState( RGBState state )
{
  const int raw = static_cast< int >( state );
  if ( state == RGBState::Temperature || raw < static_cast< int >( RGBState::Static )
       || raw > static_cast< int >( RGBState::BreatheColor ) )
    return static_cast< int >( RGBState::Static );
  return raw;
}

// Water cooler hardware slots

void FanControlTab::onWaterCoolerEnableToggled( bool enabled )
{
  if ( readOnlyPreview ) return;
  const bool prevEnabled = m_lastAppliedWcEnabled;
  if ( !m_uccdClient )
  {
    m_lastAppliedWcEnabled = enabled;
    updateWaterCoolerPolling();
    updateManualControlState();
    emit waterCoolerEnableChanged( enabled );
    return;
  }

  const bool wasBusy = m_wcEnableOp.busy;
  const quint64 gen = m_wcEnableOp.begin();
  if ( m_waterCoolerEnableCheckBox )
    m_waterCoolerEnableCheckBox->setEnabled( false );
  if ( !wasBusy )
    emit waterCoolerEnableBusyChanged( true );
  updateManualControlState();

  m_uccdClient->callBoolAsync( QStringLiteral( "EnableWaterCooler" ), { enabled }, this,
    [this, enabled, prevEnabled, gen]( bool ok, const QString &err ) {
      if ( !m_wcEnableOp.isCurrent( gen ) ) return;
      m_wcEnableOp.finish( gen );
      const bool daemonAvailable = ( !m_uccdClient || m_uccdClient->isConnected() );
      if ( m_waterCoolerEnableCheckBox )
        m_waterCoolerEnableCheckBox->setEnabled( !readOnlyPreview && daemonAvailable );
      emit waterCoolerEnableBusyChanged( false );
      if ( ok )
      {
        m_lastAppliedWcEnabled = enabled;
        updateWaterCoolerPolling();
        updateManualControlState();
        emit waterCoolerEnableChanged( enabled );
      }
      else
      {
        if ( m_waterCoolerEnableCheckBox )
        {
          const QSignalBlocker blocked( m_waterCoolerEnableCheckBox );
          m_waterCoolerEnableCheckBox->setChecked( prevEnabled );
        }
        updateWaterCoolerPolling();
        updateManualControlState();
        emit waterCoolerEnableChanged( prevEnabled );
        if ( auto *mw = qobject_cast< QMainWindow * >( window() ) )
        {
          if ( auto *sb = mw->statusBar() )
          {
            const QString msg = err.isEmpty()
              ? tr( "Failed to update water cooler state" )
              : tr( "Failed to update water cooler state: %1" ).arg( err );
            sb->showMessage( msg, 5000 );
          }
        }
      }
    } );
}

void FanControlTab::resetAllAsyncOpsOnDisconnect()
{
  m_wcEnableOp.reset();
  m_wcPumpOp.reset();
  m_wcFanOp.reset();
  m_wcLedOp.reset();
  m_renameOp.reset();
  m_mutationBusy = false;
  m_waterCoolerReadOp.reset();
}

void FanControlTab::onConnectionStatusChanged( bool connected )
{
  if ( !connected )
  {
    const bool wasEnableBusy = m_wcEnableOp.busy;
    const bool wasPumpBusy = m_wcPumpOp.busy;
    const bool wasFanBusy = m_wcFanOp.busy;
    const bool wasLedBusy = m_wcLedOp.busy;
    const bool wasRenameBusy = m_renameOp.busy;

    resetAllAsyncOpsOnDisconnect();

    if ( wasEnableBusy && m_waterCoolerEnableCheckBox )
    {
      const QSignalBlocker blocked( m_waterCoolerEnableCheckBox );
      m_waterCoolerEnableCheckBox->setChecked( m_lastAppliedWcEnabled );
    }
    if ( wasPumpBusy && m_pumpVoltageCombo &&
         m_lastAppliedPumpIndex >= 0 && m_lastAppliedPumpIndex < m_pumpVoltageCombo->count() )
    {
      const QSignalBlocker blocked( m_pumpVoltageCombo );
      m_pumpVoltageCombo->setCurrentIndex( m_lastAppliedPumpIndex );
    }
    if ( wasFanBusy && m_fanSpeedSlider )
    {
      const QSignalBlocker blocked( m_fanSpeedSlider );
      m_fanSpeedSlider->setValue( m_lastAppliedFanSpeed );
    }
    if ( wasLedBusy )
    {
      if ( m_ledOnOffCheckBox )
      {
        const QSignalBlocker blocked( m_ledOnOffCheckBox );
        m_ledOnOffCheckBox->setChecked( m_lastAppliedLedEnabled );
      }
      if ( m_ledModeCombo &&
           m_lastAppliedLedModeIndex >= 0 && m_lastAppliedLedModeIndex < m_ledModeCombo->count() )
      {
        const QSignalBlocker blocked( m_ledModeCombo );
        m_ledModeCombo->setCurrentIndex( m_lastAppliedLedModeIndex );
      }
    }
    if ( wasRenameBusy && m_fanProfileCombo )
    {
      const int idx = m_fanProfileCombo->currentIndex();
      if ( idx >= 0 )
        m_fanProfileCombo->setEditText( m_fanProfileCombo->itemText( idx ) );
    }
    if ( m_fanProfileCombo && m_fanProfileCombo->lineEdit() )
      m_fanProfileCombo->lineEdit()->setReadOnly( false );

    m_isWcConnected = false;
    if ( m_waterCoolerPollTimer ) m_waterCoolerPollTimer->stop();

    if ( m_waterCoolerEnableCheckBox ) m_waterCoolerEnableCheckBox->setEnabled( false );
    if ( m_pumpVoltageCombo )          m_pumpVoltageCombo->setEnabled( false );
    if ( m_fanSpeedSlider )            m_fanSpeedSlider->setEnabled( false );
    if ( m_ledOnOffCheckBox )          m_ledOnOffCheckBox->setEnabled( false );
    if ( m_ledModeCombo )              m_ledModeCombo->setEnabled( false );
    if ( m_colorPickerButton )         m_colorPickerButton->setEnabled( false );
    updateButtonStates( false );
    if ( wasRenameBusy )
      emit renameBusyChanged( false );
    if ( wasEnableBusy )
    {
      emit waterCoolerEnableChanged( m_lastAppliedWcEnabled );
      emit waterCoolerEnableBusyChanged( false );
    }
    return;
  }

  const bool wasEnableBusy = m_wcEnableOp.busy;
  const bool wasRenameBusy = m_renameOp.busy;
  resetAllAsyncOpsOnDisconnect();
  if ( wasRenameBusy )
    emit renameBusyChanged( false );
  if ( wasEnableBusy )
    emit waterCoolerEnableBusyChanged( false );

  if ( m_waterCoolerEnableCheckBox )
    m_waterCoolerEnableCheckBox->setEnabled( !readOnlyPreview );
  updateButtonStates( true );
  updateManualControlState();
  updateColorButtonState();
  updateWaterCoolerPolling();
  pollWaterCoolerStatus();
}

void FanControlTab::onConnected()
{
  // Don't connect if water cooler is disabled
  bool wcEnabled = m_waterCoolerEnableCheckBox ? m_waterCoolerEnableCheckBox->isChecked() : false;
  if ( !wcEnabled ) {
    onDisconnected(); // Force disconnect state
    return;
  }

  if ( m_isWcConnected ) return;
  m_isWcConnected = true;

  // Update manual control state now that water cooler is connected
  updateManualControlState();

  // LED control mode and LED checkbox are enabled unless a write is in flight
  // Color button is only enabled if mode is Static
  updateColorButtonState();
  if ( auto *mw = qobject_cast< QMainWindow * >( window() ) )
    mw->statusBar()->showMessage( tr( "Connection to water cooler successful" ) );
}

void FanControlTab::onDisconnected()
{
  if ( !m_isWcConnected ) return;
  m_isWcConnected = false;

  // Update manual control state now that water cooler is disconnected
  updateManualControlState();

  // LED control mode and LED checkbox remain enabled unless a write is in flight
  if ( m_colorPickerButton ) m_colorPickerButton->setEnabled( false );
  if ( auto *mw = qobject_cast< QMainWindow * >( window() ) )
    mw->statusBar()->clearMessage();
}

void FanControlTab::onPumpVoltageChanged( int index )
{
  if ( readOnlyPreview ) return;
  if ( index < 0 || !m_pumpVoltageCombo ) return;
  const int prevIndex = m_lastAppliedPumpIndex;
  if ( !m_uccdClient )
  {
    if ( prevIndex >= 0 && prevIndex < m_pumpVoltageCombo->count() )
    {
      const QSignalBlocker blocked( m_pumpVoltageCombo );
      m_pumpVoltageCombo->setCurrentIndex( prevIndex );
    }
    return;
  }
  const int voltage = m_pumpVoltageCombo->itemData(index).toInt();
  if (voltage != 0 && voltage != 2 && voltage != 3 && voltage != 4)
  {
    if (prevIndex >= 0 && prevIndex < m_pumpVoltageCombo->count())
    {
      const QSignalBlocker blocked(m_pumpVoltageCombo);
      m_pumpVoltageCombo->setCurrentIndex(prevIndex);
    }
    emit waterCoolerManualChanged(false, QStringLiteral("Unsupported pump voltage code (12V is disallowed)"));
    return;
  }
  const QString label = m_pumpVoltageCombo->itemText(index);
  m_waterCoolerReadOp.reset();
  const quint64 gen = m_wcPumpOp.begin();
  updateManualControlState();
  m_uccdClient->setWaterCoolerPumpVoltageAsync( voltage, this,
    [this, index, prevIndex, label, gen]( bool ok, const QString &err ) {
      if ( !m_wcPumpOp.isCurrent( gen ) ) return;
      m_wcPumpOp.finish( gen );
      updateManualControlState();
      if ( ok )
      {
        m_waterCoolerReadOp.reset();
        m_lastAppliedPumpIndex = index;
        emit waterCoolerManualChanged( false, "Water cooler pump set to " + label );
      }
      else
      {
        if ( m_pumpVoltageCombo && prevIndex >= 0 && prevIndex < m_pumpVoltageCombo->count() )
        {
          const QSignalBlocker blocked( m_pumpVoltageCombo );
          m_pumpVoltageCombo->setCurrentIndex( prevIndex );
        }
        if ( auto *mw = qobject_cast< QMainWindow * >( window() ) )
        {
          if ( auto *sb = mw->statusBar() )
          {
            const QString msg = err.isEmpty()
              ? tr( "Failed to set water cooler pump voltage" )
              : tr( "Failed to set water cooler pump voltage: %1" ).arg( err );
            sb->showMessage( msg, 5000 );
          }
        }
      }
    } );
}

void FanControlTab::onFanSpeedChanged( int speed )
{
  if ( readOnlyPreview ) return;
  const int prevSpeed = m_lastAppliedFanSpeed;
  if ( !m_uccdClient )
  {
    if ( m_fanSpeedSlider )
    {
      const QSignalBlocker blocked( m_fanSpeedSlider );
      m_fanSpeedSlider->setValue( prevSpeed );
    }
    return;
  }
  m_waterCoolerReadOp.reset();
  const quint64 gen = m_wcFanOp.begin();
  updateManualControlState();
  m_uccdClient->callBoolAsync( QStringLiteral( "SetWaterCoolerFanSpeed" ), { speed }, this,
    [this, speed, prevSpeed, gen]( bool ok, const QString &err ) {
      if ( !m_wcFanOp.isCurrent( gen ) ) return;
      m_wcFanOp.finish( gen );
      updateManualControlState();
      if ( ok )
      {
        m_waterCoolerReadOp.reset();
        m_lastAppliedFanSpeed = speed;
        emit waterCoolerManualChanged( false, QString( "Water cooler fan set to %1%" ).arg( speed ) );
      }
      else
      {
        if ( m_fanSpeedSlider )
        {
          const QSignalBlocker blocked( m_fanSpeedSlider );
          m_fanSpeedSlider->setValue( prevSpeed );
        }
        if ( auto *mw = qobject_cast< QMainWindow * >( window() ) )
        {
          if ( auto *sb = mw->statusBar() )
          {
            const QString msg = err.isEmpty()
              ? tr( "Failed to set water cooler fan speed" )
              : tr( "Failed to set water cooler fan speed: %1" ).arg( err );
            sb->showMessage( msg, 5000 );
          }
        }
      }
    } );
}

void FanControlTab::onLEDOnOffChanged( bool enabled )
{
  if ( readOnlyPreview )
  {
    updateColorButtonState();
    return;
  }
  const bool prevEnabled = m_lastAppliedLedEnabled;
  if ( !m_uccdClient )
  {
    if ( m_ledOnOffCheckBox )
    {
      const QSignalBlocker blocked( m_ledOnOffCheckBox );
      m_ledOnOffCheckBox->setChecked( prevEnabled );
    }
    updateColorButtonState();
    return;
  }
  const quint64 gen = m_wcLedOp.begin();
  updateColorButtonState();

  auto onDone = [this, enabled, prevEnabled, gen]( bool ok, const QString &err ) {
    if ( !m_wcLedOp.isCurrent( gen ) ) return;
    m_wcLedOp.finish( gen );
    if ( ok )
    {
      m_lastAppliedLedEnabled = enabled;
    }
    else
    {
      if ( m_ledOnOffCheckBox )
      {
        const QSignalBlocker blocked( m_ledOnOffCheckBox );
        m_ledOnOffCheckBox->setChecked( prevEnabled );
      }
      if ( auto *mw = qobject_cast< QMainWindow * >( window() ) )
      {
        if ( auto *sb = mw->statusBar() )
        {
          const QString msg = err.isEmpty()
            ? QStringLiteral( "Failed to update water cooler LED state" )
            : QStringLiteral( "Failed to update water cooler LED state: %1" ).arg( err );
          sb->showMessage( msg, 5000 );
        }
      }
    }
    updateColorButtonState();
  };

  if ( enabled )
  {
    RGBState mode = m_ledModeCombo
      ? static_cast< RGBState >( m_ledModeCombo->currentData().toInt() )
      : RGBState::Static;
    m_uccdClient->callBoolAsync( QStringLiteral( "SetWaterCoolerLEDColor" ),
      { m_currentRed, m_currentGreen, m_currentBlue, dbusLedModeForState( mode ) }, this, std::move( onDone ) );
  }
  else
  {
    m_uccdClient->callBoolAsync( QStringLiteral( "TurnOffWaterCoolerLED" ), {}, this, std::move( onDone ) );
  }
}

void FanControlTab::onLEDModeChanged( int index )
{
  if ( readOnlyPreview )
  {
    updateColorButtonState();
    return;
  }
  if ( index < 0 || !m_ledModeCombo ) return;
  const int prevIndex = m_lastAppliedLedModeIndex;
  if ( !m_ledOnOffCheckBox || !m_ledOnOffCheckBox->isChecked() )
  {
    m_lastAppliedLedModeIndex = index;
    updateColorButtonState();
    return;
  }
  if ( !m_uccdClient )
  {
    if ( m_ledModeCombo && prevIndex >= 0 && prevIndex < m_ledModeCombo->count() )
    {
      const QSignalBlocker blocked( m_ledModeCombo );
      m_ledModeCombo->setCurrentIndex( prevIndex );
    }
    updateColorButtonState();
    return;
  }
  const quint64 gen = m_wcLedOp.begin();
  updateColorButtonState();
  RGBState mode = static_cast< RGBState >( m_ledModeCombo->currentData().toInt() );
  m_uccdClient->callBoolAsync( QStringLiteral( "SetWaterCoolerLEDColor" ),
    { m_currentRed, m_currentGreen, m_currentBlue, dbusLedModeForState( mode ) }, this,
    [this, index, prevIndex, gen]( bool ok, const QString &err ) {
      if ( !m_wcLedOp.isCurrent( gen ) ) return;
      m_wcLedOp.finish( gen );
      if ( ok )
      {
        m_lastAppliedLedModeIndex = index;
      }
      else
      {
        if ( m_ledModeCombo && prevIndex >= 0 && prevIndex < m_ledModeCombo->count() )
        {
          const QSignalBlocker blocked( m_ledModeCombo );
          m_ledModeCombo->setCurrentIndex( prevIndex );
        }
        if ( auto *mw = qobject_cast< QMainWindow * >( window() ) )
        {
          if ( auto *sb = mw->statusBar() )
          {
            const QString msg = err.isEmpty()
              ? QStringLiteral( "Failed to update water cooler LED mode" )
              : QStringLiteral( "Failed to update water cooler LED mode: %1" ).arg( err );
            sb->showMessage( msg, 5000 );
          }
        }
      }
      updateColorButtonState();
    } );
}

void FanControlTab::onColorPickerClicked()
{
  if ( readOnlyPreview || m_wcLedOp.busy ) return;
  QColor currentColor( m_currentRed, m_currentGreen, m_currentBlue );
  QPointer< FanControlTab > self( this );
  QColor color = QColorDialog::getColor( currentColor, this, "Choose LED Color", QColorDialog::DontUseNativeDialog );
  if ( !self || !color.isValid() || m_wcLedOp.busy ) return;
  if ( m_uccdClient && !m_uccdClient->isConnected() ) return;
  // R8-R10-01: capture rollback baseline after modal dialog returns so fresh poll state is preserved.
  const int prevR = m_currentRed, prevG = m_currentGreen, prevB = m_currentBlue;
  const int r = color.red(), g = color.green(), b = color.blue();
  const auto applyButtonColor = [this]( int cr, int cg, int cb ) {
    if ( m_colorPickerButton )
      m_colorPickerButton->setStyleSheet(
        QString( "QPushButton { border-left: 4px solid rgb(%1, %2, %3); }" ).arg( cr ).arg( cg ).arg( cb ) );
  };
  RGBState mode = m_ledModeCombo
    ? static_cast< RGBState >( m_ledModeCombo->currentData().toInt() )
    : RGBState::Static;
  if ( m_ledOnOffCheckBox && m_ledOnOffCheckBox->isChecked() && m_uccdClient )
  {
    // R8-R10-02: call SetWaterCoolerLEDColor directly (matching onLEDOnOffChanged / onLEDModeChanged)
    // to avoid TOCTOU or silent local mutation on a transient GetWaterCoolerConnected failure.
    const int modeInt = dbusLedModeForState( mode );
    const quint64 gen = m_wcLedOp.begin();
    updateColorButtonState();
    m_uccdClient->callBoolAsync( QStringLiteral( "SetWaterCoolerLEDColor" ),
      { r, g, b, modeInt }, this,
      [this, r, g, b, prevR, prevG, prevB, gen, applyButtonColor]( bool ok, const QString &err ) {
        if ( !m_wcLedOp.isCurrent( gen ) ) return;
        m_wcLedOp.finish( gen );
        if ( ok )
        {
          m_currentRed = r;
          m_currentGreen = g;
          m_currentBlue = b;
          applyButtonColor( r, g, b );
        }
        else
        {
          m_currentRed = prevR;
          m_currentGreen = prevG;
          m_currentBlue = prevB;
          applyButtonColor( prevR, prevG, prevB );
          if ( auto *mw = qobject_cast< QMainWindow * >( window() ) )
          {
            if ( auto *sb = mw->statusBar() )
            {
              const QString msg = err.isEmpty()
                ? QStringLiteral( "Failed to update water cooler LED color" )
                : QStringLiteral( "Failed to update water cooler LED color: %1" ).arg( err );
              sb->showMessage( msg, 5000 );
            }
          }
        }
        updateColorButtonState();
      } );
    return;
  }
  m_currentRed = r;
  m_currentGreen = g;
  m_currentBlue = b;
  applyButtonColor( r, g, b );
}

void FanControlTab::setWaterCoolerAutoControl( bool autoControl )
{
  m_autoControl = autoControl;

  // Update manual control state considering all factors
  updateManualControlState();
}

void FanControlTab::updateManualControlState()
{
  // Manual controls are enabled when:
  // 1. Water cooler is enabled (checkbox checked)
  // 2. Water cooler is connected (hardware connection)
  // 3. Auto control is disabled (manual control allowed)
  // 4. No async D-Bus/Polkit write is currently in flight
  const bool daemonAvailable = ( !m_uccdClient || m_uccdClient->isConnected() );
  bool wcEnabled = m_waterCoolerEnableCheckBox ? m_waterCoolerEnableCheckBox->isChecked() : false;
  bool enableManualControls = daemonAvailable && wcEnabled && m_isWcConnected && !m_autoControl && !m_wcEnableOp.busy && !readOnlyPreview;

  if ( m_pumpVoltageCombo )
    m_pumpVoltageCombo->setEnabled( enableManualControls && !m_wcPumpOp.busy );
  if ( m_fanSpeedSlider )
    m_fanSpeedSlider->setEnabled( enableManualControls && !m_wcFanOp.busy );
}

void FanControlTab::updateWaterCoolerPolling()
{
  if ( !m_waterCoolerPollTimer ) return;

  bool wcEnabled = m_waterCoolerSupported &&
                   ( m_waterCoolerEnableCheckBox ? m_waterCoolerEnableCheckBox->isChecked() : false );

  const bool daemonAvailable = ( !m_uccdClient || m_uccdClient->isConnected() );
  if ( wcEnabled ) {
    if ( isVisible() && isWaterCoolerSubTabActive() && daemonAvailable ) {
      if ( !m_waterCoolerPollTimer->isActive() )
        m_waterCoolerPollTimer->start( 2000 );
    } else {
      m_waterCoolerPollTimer->stop();
    }
  } else {
    m_waterCoolerReadOp.reset();
    m_waterCoolerPollTimer->stop();
    onDisconnected();
  }
}

void FanControlTab::updateColorButtonState()
{
  const bool daemonAvailable = ( !m_uccdClient || m_uccdClient->isConnected() );
  if ( m_ledOnOffCheckBox )
    m_ledOnOffCheckBox->setEnabled( daemonAvailable && !m_wcLedOp.busy && !readOnlyPreview );
  if ( m_ledModeCombo )
    m_ledModeCombo->setEnabled( daemonAvailable && !m_wcLedOp.busy && !readOnlyPreview );
  if ( !m_colorPickerButton || !m_ledModeCombo ) return;

  // Enable color button only when mode is Static, LED is enabled, daemon is available, and no write is in flight
  RGBState currentMode = static_cast< RGBState >( m_ledModeCombo->currentData().toInt() );
  bool isStaticMode = ( currentMode == RGBState::Static );
  bool isLEDEnabled = m_ledOnOffCheckBox ? m_ledOnOffCheckBox->isChecked() : false;

  m_colorPickerButton->setEnabled( daemonAvailable && m_isWcConnected && !m_wcLedOp.busy && isStaticMode && isLEDEnabled && !readOnlyPreview );
}

} // namespace ucc
