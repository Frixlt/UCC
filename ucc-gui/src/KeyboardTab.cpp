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

#include "MainWindow.hpp"
#include <QDebug>
#include "AsyncRead.hpp"
#include "FluentTheme.hpp"
#include "PreviewMode.hpp"
#include <QVBoxLayout>
#include <QHBoxLayout>
#include <QLabel>
#include <QComboBox>
#include <QPushButton>
#include <QScrollArea>
#include <QSlider>
#include <QColorDialog>
#include <QJsonDocument>
#include <QJsonObject>
#include <QJsonArray>
#include <QMessageBox>
#include <QPointer>
#include <QSignalBlocker>
#include <QUuid>

namespace ucc
{

void MainWindow::syncKeyboardVisualizerLayout()
{
  if ( !m_keyboardVisualizer || !m_keyboardLightingLayout || !m_profileManager )
    return;
  const bool desiredCalibrated = m_keyboardHardwareCalibrated
    || ( m_profileManager->keyboardLayout() == QLatin1String( "frixit-mechrevo" ) );
  if ( desiredCalibrated == m_keyboardCalibrated )
    return;
  m_keyboardCalibrated = desiredCalibrated;
  const QJsonArray savedState = m_keyboardVisualizer->getJSONState();
  const bool wasEnabled = m_keyboardVisualizer->isEnabled();
  QWidget *parentWidget = m_keyboardVisualizer->parentWidget();
  const int layoutIdx = m_keyboardLightingLayout->indexOf( m_keyboardVisualizer );
  m_keyboardLightingLayout->removeWidget( m_keyboardVisualizer );
  m_keyboardVisualizer->disconnect( this );
  m_keyboardVisualizer->deleteLater();
  m_keyboardVisualizer = new KeyboardVisualizerWidget(
    m_keyboardZones, m_keyboardMaxBrightness, parentWidget, m_keyboardCalibrated, m_keyboardLedIds );
  m_keyboardVisualizer->setEnabled( wasEnabled );
  m_keyboardVisualizer->setMinimumHeight( 300 );
  m_keyboardVisualizer->setMaximumHeight( 380 );
  if ( !savedState.isEmpty() )
  {
    const QSignalBlocker blocker( m_keyboardVisualizer );
    m_keyboardVisualizer->updateFromJSON( savedState );
  }
  if ( layoutIdx >= 0 )
    m_keyboardLightingLayout->insertWidget( layoutIdx, m_keyboardVisualizer );
  else
    m_keyboardLightingLayout->addWidget( m_keyboardVisualizer );
  connect( m_keyboardVisualizer, &KeyboardVisualizerWidget::colorsChanged,
           this, &MainWindow::onKeyboardVisualizerColorsChanged );
}

void MainWindow::connectKeyboardHardwareSignals()
{
  if ( m_keyboardHardwareSignalsConnected )
    return;
  if ( !m_keyboardBrightnessSlider && !m_keyboardColorButton && !m_keyboardVisualizer )
    return;
  m_keyboardHardwareSignalsConnected = true;

  if(m_keyboardBrightnessSlider) connect( m_keyboardBrightnessSlider, &QSlider::valueChanged,
           this, &MainWindow::onKeyboardBrightnessChanged );
  if (m_keyboardBrightnessSlider) connect(m_keyboardBrightnessSlider, &QSlider::sliderReleased,
    this, [this] { onKeyboardBrightnessChanged(m_keyboardBrightnessSlider->value()); });

  if(m_keyboardColorButton) connect( m_keyboardColorButton, &QPushButton::clicked,
           this, &MainWindow::onKeyboardColorClicked );

  if(m_keyboardVisualizer) connect( m_keyboardVisualizer, &KeyboardVisualizerWidget::colorsChanged,
           this, &MainWindow::onKeyboardVisualizerColorsChanged );
}

void MainWindow::connectKeyboardBacklightPageWidgets()
{
  connectKeyboardHardwareSignals();

  connect( m_keyboardProfileCombo, QOverload< int >::of( &QComboBox::currentIndexChanged ),
           this, [this]( int index ) {
    if ( index >= 0 )
      onKeyboardProfileChanged( m_keyboardProfileCombo->itemData( index ).toString() );
  } );

  if ( auto *lineEdit = m_keyboardProfileCombo->lineEdit() )
  {
    connect( lineEdit, &QLineEdit::editingFinished,
             this, &MainWindow::onKeyboardProfileComboRenamed );

    connect( lineEdit, &QLineEdit::textChanged,
             this, [this]() { updateKeyboardProfileButtonStates(); } );
  }

  connect( m_copyKeyboardProfileButton, &QPushButton::clicked,
           this, &MainWindow::onCopyKeyboardProfileClicked );

  connect( m_saveKeyboardProfileButton, &QPushButton::clicked,
           this, &MainWindow::onSaveKeyboardProfileClicked );

  connect( m_removeKeyboardProfileButton, &QPushButton::clicked,
           this, &MainWindow::onRemoveKeyboardProfileClicked );
}

void MainWindow::setupKeyboardBacklightPage()
{
  auto *page=new QWidget();auto *pageLayout=new QVBoxLayout(page);pageLayout->setContentsMargins(0,0,0,0);
  auto *scroll=new QScrollArea(page);scroll->setWidgetResizable(true);pageLayout->addWidget(scroll);
  auto *keyboardWidget=new QWidget();scroll->setWidget(keyboardWidget);
  auto *mainLayout=new QVBoxLayout(keyboardWidget);mainLayout->setContentsMargins(0,0,0,0);mainLayout->setSpacing(16);
  auto *profileCard=FluentTheme::createCard();

  // Keyboard profile controls
  auto *profileLayout=new QHBoxLayout(profileCard);
  profileLayout->setContentsMargins(24,16,24,16);
  profileLayout->setSpacing(12);
  QLabel *profileLabel = new QLabel( "Keyboard Profile:" );
  m_keyboardProfileCombo = new QComboBox();
  m_keyboardProfileCombo->setEditable( !readOnlyPreview );
  m_keyboardProfileCombo->setInsertPolicy( QComboBox::NoInsert );
  m_keyboardProfileCombo->setSizeAdjustPolicy( QComboBox::AdjustToMinimumContentsLengthWithIcon );
  m_keyboardProfileCombo->setMinimumContentsLength( 10 );

  // Add custom keyboard profiles from settings
  for ( const auto &v : m_profileManager->customKeyboardProfilesData() )
  {
    QJsonObject o = v.toObject();
    m_keyboardProfileCombo->addItem( o["name"].toString(), o["id"].toString() );
  }

  m_copyKeyboardProfileButton = new QPushButton("Copy");
  m_saveKeyboardProfileButton = new QPushButton("Save && Apply");
  m_saveKeyboardProfileButton->setProperty("primary",true);
  m_removeKeyboardProfileButton = new QPushButton("Remove");

  profileLayout->addWidget( profileLabel );
  profileLayout->addWidget( m_keyboardProfileCombo, 1 );
  profileLayout->addWidget( m_copyKeyboardProfileButton );
  profileLayout->addWidget( m_saveKeyboardProfileButton );
  profileLayout->addWidget( m_removeKeyboardProfileButton );
  mainLayout->addWidget(profileCard);

  auto *lightingCard=FluentTheme::createCard();auto *lightingLayout=new QVBoxLayout(lightingCard);
  lightingLayout->setContentsMargins(20,18,20,18);lightingLayout->setSpacing(16);
  auto *lightingTitle=new QLabel("Keyboard backlight");lightingTitle->setObjectName("cardTitle");lightingLayout->addWidget(lightingTitle);
  mainLayout->addWidget(lightingCard);

  m_keyboardWidget = keyboardWidget;
  m_keyboardLightingLayout = lightingLayout;
  m_keyboardStatusLabel = new QLabel( "Keyboard backlight not available." );
  lightingLayout->addWidget( m_keyboardStatusLabel );

  updateKeyboardProfileButtonStates();

  mainLayout->addStretch();
  m_lightingTabs->addTab( page, "Keyboard" );
}

void MainWindow::refreshKeyboardBacklightCapabilitiesAsync()
{
  if ( m_keyboardBacklightInitialized || !m_UccdClient || !m_UccdClient->isConnected() )
    return;
  const quint64 gen = ++m_kbInfoReadGen;
  readUccdAsync( this, QStringLiteral( "GetKeyboardBacklightCapabilitiesJSON" ), {},
    [this, gen]( std::optional< QVariant > val ) {
      if ( m_closing || gen != m_kbInfoReadGen || m_keyboardBacklightInitialized )
        return;
      if ( !val )
      {
        if ( m_keyboardStatusLabel )
          m_keyboardStatusLabel->setText( QStringLiteral( "Keyboard backlight not available." ) );
        return;
      }
      applyKeyboardBacklightInfo( val->toString() );
    } );
}

void MainWindow::applyKeyboardBacklightInfo( const QString &infoJson )
{
  if ( m_keyboardBacklightInitialized || !m_keyboardLightingLayout )
    return;

  const QJsonDocument doc = QJsonDocument::fromJson( infoJson.toUtf8() );
  if ( !doc.isObject() || !doc.object().contains( QStringLiteral( "zones" ) ) )
  {
    if ( m_keyboardStatusLabel )
      m_keyboardStatusLabel->setText( QStringLiteral( "Keyboard backlight not available." ) );
    return;
  }

  const QJsonObject caps = doc.object();
  const int zones = std::clamp( caps["zones"].toInt(), 0, 256 );
  const int maxBrightness = std::max( 0, caps["maxBrightness"].toInt() );
  const int maxRed = caps["maxRed"].toInt();
  const int maxGreen = caps["maxGreen"].toInt();
  const int maxBlue = caps["maxBlue"].toInt();

  m_keyboardBacklightInitialized = true;

  if ( zones <= 0 )
  {
    if ( m_keyboardStatusLabel )
      m_keyboardStatusLabel->setText( QStringLiteral( "Keyboard backlight not supported on this device." ) );
    updateKeyboardProfileButtonStates();
    return;
  }

  m_keyboardZones = zones;
  m_keyboardMaxBrightness = maxBrightness;

  if ( m_keyboardStatusLabel )
  {
    m_keyboardLightingLayout->removeWidget( m_keyboardStatusLabel );
    m_keyboardStatusLabel->deleteLater();
    m_keyboardStatusLabel = nullptr;
  }

  QHBoxLayout *brightnessLayout = new QHBoxLayout();
  brightnessLayout->setContentsMargins( 0, 16, 0, 0 );
  brightnessLayout->setSpacing( 12 );

  QLabel *brightnessLabel = new QLabel( "Brightness:" );
  m_keyboardBrightnessSlider = new QSlider( Qt::Horizontal );
  m_keyboardBrightnessSlider->setMinimum( 0 );
  m_keyboardBrightnessSlider->setMaximum( maxBrightness );
  const bool keyboardEditable = m_UccdClient && m_UccdClient->isConnected() && !readOnlyPreview;
  m_keyboardBrightnessSlider->setValue( maxBrightness );
  m_keyboardBrightnessSlider->setEnabled( keyboardEditable );
  m_keyboardBrightnessValueLabel = new QLabel( QString::number( maxBrightness ) );
  m_keyboardBrightnessValueLabel->setMinimumWidth( 40 );

  brightnessLayout->addWidget( brightnessLabel );
  brightnessLayout->addWidget( m_keyboardBrightnessSlider, 1 );
  brightnessLayout->addWidget( m_keyboardBrightnessValueLabel );
  FluentTheme::styleSliderRow( brightnessLayout, m_keyboardBrightnessValueLabel );

  if ( maxRed > 0 && maxGreen > 0 && maxBlue > 0 )
  {
    m_keyboardColorLabel = new QLabel( "Color:" );
    m_keyboardColorLabel->setObjectName( "muted" );
    m_keyboardColorButton = new QPushButton( "Choose Color" );
    m_keyboardColorButton->setEnabled( keyboardEditable );
    brightnessLayout->addWidget( m_keyboardColorLabel );
    brightnessLayout->addWidget( m_keyboardColorButton );
  }

  if ( zones > 1 )
  {
    m_keyboardLedIds = caps["ledIds"].toArray();
    m_keyboardHardwareCalibrated =
      m_boardName == QLatin1String( "YAOSHI Series-X6AR55xY" )
      || m_laptopModel.contains( QLatin1String( "MECHREVO YAOSHI Series-X6AR55xY" ) );
    m_keyboardCalibrated = m_keyboardHardwareCalibrated
      || ( m_profileManager && m_profileManager->keyboardLayout() == QLatin1String( "frixit-mechrevo" ) );
    m_keyboardVisualizer = new KeyboardVisualizerWidget(
      m_keyboardZones, m_keyboardMaxBrightness, m_keyboardWidget,
      m_keyboardCalibrated, m_keyboardLedIds );
    m_keyboardVisualizer->setEnabled( keyboardEditable );
    m_keyboardLightingLayout->addWidget( m_keyboardVisualizer );
    m_keyboardVisualizer->setMinimumHeight( 300 );
    m_keyboardVisualizer->setMaximumHeight( 380 );
  }
  m_keyboardLightingLayout->addLayout( brightnessLayout );

  connectKeyboardHardwareSignals();
  updateKeyboardProfileButtonStates();
  refreshKeyboardLightingState();
}

void MainWindow::reloadKeyboardProfiles()
{
  if ( m_keyboardProfileCombo )
  {
    // Remember current selection so we can restore it after rebuild
    const QString prevId = m_keyboardProfileCombo->currentData().toString();

    // Block signals during combo rebuild to prevent spurious profile loads
    const QSignalBlocker blocker( m_keyboardProfileCombo );

    m_keyboardProfileCombo->clear();
    for ( const auto &v : m_profileManager->customKeyboardProfilesData() )
    {
      const QJsonObject o = v.toObject();
      m_keyboardProfileCombo->addItem( o[QStringLiteral("name")].toString(), o[QStringLiteral("id")].toString() );
    }

    // Restore previous selection by ID
    if ( !prevId.isEmpty() )
    {
      const int idx = m_keyboardProfileCombo->findData( prevId );
      if ( idx >= 0 )
        m_keyboardProfileCombo->setCurrentIndex( idx );
    }
  }

  updateKeyboardProfileButtonStates();
}

void MainWindow::updateKeyboardProfileButtonStates()
{
  if ( not m_keyboardProfileCombo or not m_copyKeyboardProfileButton or not m_removeKeyboardProfileButton or not m_saveKeyboardProfileButton )
    return;

  bool hasProfile = ( m_keyboardProfileCombo->count() > 0 );
  bool hasSelection = hasProfile || !m_keyboardProfileCombo->currentText().trimmed().isEmpty();
  bool canRemove = ( m_keyboardProfileCombo->count() > 1 ); // Keep at least one profile

  const bool hwSupported = ( m_keyboardBrightnessSlider != nullptr || m_keyboardVisualizer != nullptr );
  const bool canMutate = hwSupported && m_UccdClient && m_UccdClient->isConnected() && !readOnlyPreview;

  m_keyboardProfileCombo->setEnabled( canMutate && !m_keyboardMutationOp.busy );
  m_copyKeyboardProfileButton->setEnabled( hasProfile && canMutate && !m_keyboardMutationOp.busy );
  m_saveKeyboardProfileButton->setEnabled( hasSelection && canMutate && !m_keyboardMutationOp.busy );
  m_removeKeyboardProfileButton->setEnabled( canRemove && canMutate && !m_keyboardMutationOp.busy );
}

void MainWindow::updateKeyboardAppearanceLabels( bool updateColor )
{
  if (m_keyboardBrightnessSlider && m_keyboardBrightnessValueLabel) {
    const int value = m_keyboardBrightnessSlider->value();
    const int maximum = m_keyboardBrightnessSlider->maximum();
    const QString pctText = QString::number(maximum > 0 ? qRound(100.0 * value / maximum) : 0) + QLatin1Char('%');
    if (m_keyboardBrightnessValueLabel->text() != pctText)
      m_keyboardBrightnessValueLabel->setText(pctText);
    const QString tipText = QStringLiteral("Device value: %1 / %2").arg(value).arg(maximum);
    if (m_keyboardBrightnessValueLabel->toolTip() != tipText)
      m_keyboardBrightnessValueLabel->setToolTip(tipText);
  }
  if (!updateColor)
    return;
  if (m_keyboardVisualizer && m_keyboardColorLabel) {
    const auto uniform = m_keyboardVisualizer->uniformColor();
    const QString labelText = uniform
      ? QStringLiteral("Color: ") + uniform->name().toUpper()
      : QStringLiteral("Color: Mixed");
    if (m_keyboardColorLabel->text() != labelText)
      m_keyboardColorLabel->setText(labelText);
  }
  else if (m_keyboardColorLabel && m_singleZoneKeyboardColor.isValid()) {
    const QString labelText = QStringLiteral("Color: ") + m_singleZoneKeyboardColor.name().toUpper();
    if (m_keyboardColorLabel->text() != labelText)
      m_keyboardColorLabel->setText(labelText);
  }
}

void MainWindow::onKeyboardBrightnessChanged( int value )
{
  updateKeyboardAppearanceLabels( false );

  if ( m_initializing || readOnlyPreview )
    return;

  m_keyboardProfileDirty = true;

  // Update visualizer preview - block colorsChanged signal to avoid double hardware write
  if ( m_keyboardVisualizer )
  {
    {
      const QSignalBlocker blocker( m_keyboardVisualizer );
      m_keyboardVisualizer->setGlobalBrightness( value );
    }

    // Preview during dragging; send one hardware update after release.
    if (m_keyboardBrightnessSlider && m_keyboardBrightnessSlider->isSliderDown()) return;

    // Apply the final brightness together with the current colors.
    QJsonArray statesArray = m_keyboardVisualizer->getJSONState();
    if ( !statesArray.empty() )
    {
      if ( !m_UccdClient || !m_UccdClient->isConnected() )
        return;
      QJsonDocument doc( statesArray );
      const quint64 gen = ++m_keyboardLightingGen;
      m_UccdClient->setKeyboardBacklightAsync( doc.toJson( QJsonDocument::Compact ).toStdString(), this,
        [this, gen]( bool ok, const QString &err ) {
          if ( m_closing || gen != m_keyboardLightingGen || !m_UccdClient || !m_UccdClient->isConnected() )
            return;
          if ( !ok )
          {
            statusBar()->showMessage(
              err.isEmpty() ? QStringLiteral( "Failed to set keyboard backlight" )
                            : QStringLiteral( "Failed to set keyboard backlight: %1" ).arg( err ),
              4000 );
            refreshKeyboardLightingState( true );
          }
        } );
    }
  }
  else
  {
    if (m_keyboardBrightnessSlider && m_keyboardBrightnessSlider->isSliderDown()) return;

    QJsonArray statesArray;
    QJsonObject state;
    state["mode"] = 0;
    state["brightness"] = value;
    state["red"] = m_singleZoneKeyboardColor.red();
    state["green"] = m_singleZoneKeyboardColor.green();
    state["blue"] = m_singleZoneKeyboardColor.blue();
    statesArray.append( state );

    if ( !m_UccdClient || !m_UccdClient->isConnected() )
      return;
    QJsonDocument doc( statesArray );
    const quint64 gen = ++m_keyboardLightingGen;
    m_UccdClient->setKeyboardBacklightAsync( doc.toJson( QJsonDocument::Compact ).toStdString(), this,
      [this, gen]( bool ok, const QString &err ) {
        if ( m_closing || gen != m_keyboardLightingGen || !m_UccdClient || !m_UccdClient->isConnected() )
          return;
        if ( !ok )
        {
          statusBar()->showMessage(
            err.isEmpty() ? QStringLiteral( "Failed to set keyboard backlight" )
                          : QStringLiteral( "Failed to set keyboard backlight: %1" ).arg( err ),
            4000 );
          readUccdAsync( this, QStringLiteral( "GetKeyboardBacklightStatesJSON" ), {},
            [this, gen]( std::optional< QVariant > val ) {
              if ( m_closing || gen != m_keyboardLightingGen || !m_UccdClient || !m_UccdClient->isConnected() )
                return;
              if ( !val )
                return;
              const QJsonDocument statesDoc = QJsonDocument::fromJson( val->toString().toUtf8() );
              if ( statesDoc.isArray() && !statesDoc.array().isEmpty() )
              {
                const QJsonObject first = statesDoc.array().first().toObject();
                const int hwBrightness = first["brightness"].toInt( -1 );
                if ( first.contains( "red" ) && first.contains( "green" ) && first.contains( "blue" ) )
                  m_singleZoneKeyboardColor = QColor(
                    qBound( 0, first["red"].toInt(), 255 ),
                    qBound( 0, first["green"].toInt(), 255 ),
                    qBound( 0, first["blue"].toInt(), 255 ) );
                if ( hwBrightness >= 0 && m_keyboardBrightnessSlider && !m_keyboardBrightnessSlider->isSliderDown() )
                {
                  const QSignalBlocker sliderBlocker( m_keyboardBrightnessSlider );
                  m_keyboardBrightnessSlider->setValue( hwBrightness );
                }
                updateKeyboardAppearanceLabels();
              }
            } );
        }
      } );
  }
}

void MainWindow::onKeyboardColorClicked()
{
  if ( readOnlyPreview )
    return;

  // Open color dialog
  QPointer< MainWindow > self( this );
  QColor color = QColorDialog::getColor( Qt::white, this, "Choose Keyboard Color", QColorDialog::DontUseNativeDialog );
  if ( !self || m_closing )
    return;
  if ( color.isValid() )
  {
    if ( !m_UccdClient || !m_UccdClient->isConnected() )
      return;
    m_keyboardProfileDirty = true;
    // Update visualizer if it exists
    if ( m_keyboardVisualizer )
      m_keyboardVisualizer->setGlobalColor( color );
    else
    {
      // Fallback for single zone keyboards
      const QColor previousColor = m_singleZoneKeyboardColor;
      m_singleZoneKeyboardColor = color;
      updateKeyboardAppearanceLabels();
      int brightness = m_keyboardBrightnessSlider ? m_keyboardBrightnessSlider->value() : 0;

      QJsonArray statesArray;
      QJsonObject state;
      state["mode"] = 0; // Static
      state["brightness"] = brightness;
      state["red"] = color.red();
      state["green"] = color.green();
      state["blue"] = color.blue();
      statesArray.append( state );

      QJsonDocument doc( statesArray );
      QString json = doc.toJson( QJsonDocument::Compact );

      const quint64 gen = ++m_keyboardLightingGen;
      m_UccdClient->setKeyboardBacklightAsync( json.toStdString(), this,
        [this, gen, previousColor]( bool ok, const QString &err ) {
          if ( m_closing || gen != m_keyboardLightingGen || !m_UccdClient || !m_UccdClient->isConnected() )
            return;
          if ( !ok )
          {
            statusBar()->showMessage(
              err.isEmpty() ? QStringLiteral( "Failed to set keyboard backlight" )
                            : QStringLiteral( "Failed to set keyboard backlight: %1" ).arg( err ),
              4000 );
            readUccdAsync( this, QStringLiteral( "GetKeyboardBacklightStatesJSON" ), {},
              [this, gen, previousColor]( std::optional< QVariant > val ) {
                if ( m_closing || gen != m_keyboardLightingGen || !m_UccdClient || !m_UccdClient->isConnected() )
                  return;
                bool restoredFromHw = false;
                if ( val )
                {
                  const QJsonDocument statesDoc = QJsonDocument::fromJson( val->toString().toUtf8() );
                  if ( statesDoc.isArray() && !statesDoc.array().isEmpty() )
                  {
                    const QJsonObject first = statesDoc.array().first().toObject();
                    if ( first.contains( "red" ) && first.contains( "green" ) && first.contains( "blue" ) )
                    {
                      m_singleZoneKeyboardColor = QColor(
                        qBound( 0, first["red"].toInt(), 255 ),
                        qBound( 0, first["green"].toInt(), 255 ),
                        qBound( 0, first["blue"].toInt(), 255 ) );
                      restoredFromHw = true;
                    }
                  }
                }
                if ( !restoredFromHw )
                  m_singleZoneKeyboardColor = previousColor;
                updateKeyboardAppearanceLabels();
              } );
          }
        } );
    }
  }
}

void MainWindow::onKeyboardVisualizerColorsChanged()
{
  if ( not m_keyboardVisualizer )
  {
    updateKeyboardAppearanceLabels();
    return;
  }

  updateKeyboardAppearanceLabels( true );
  if ( m_initializing || readOnlyPreview )
    return;

  const QJsonArray statesArray = m_keyboardVisualizer->getJSONState();

  m_keyboardProfileDirty = true;

  if ( statesArray.empty() )
    return;

  if ( !m_UccdClient || !m_UccdClient->isConnected() )
    return;

  QJsonDocument doc( statesArray );
  QString json = doc.toJson( QJsonDocument::Compact );

  const quint64 gen = ++m_keyboardLightingGen;
  m_UccdClient->setKeyboardBacklightAsync( json.toStdString(), this,
    [this, gen]( bool ok, const QString &err ) {
      if ( m_closing || gen != m_keyboardLightingGen || !m_UccdClient || !m_UccdClient->isConnected() )
        return;
      if ( !ok )
      {
        statusBar()->showMessage(
          err.isEmpty() ? QStringLiteral( "Failed to set keyboard backlight" )
                        : QStringLiteral( "Failed to set keyboard backlight: %1" ).arg( err ),
          4000 );
        refreshKeyboardLightingState( true );
      }
    } );
}

void MainWindow::onKeyboardProfileChanged(const QString& profileId)
{
  if ( profileId.isEmpty() )
    return;

  // Get the keyboard profile data by ID
  QString json = m_profileManager->getKeyboardProfile( profileId );
  qDebug() << "[KBD PROFILE] loading profile:" << profileId << "json length:" << json.size();

  if ( json.isEmpty() or json == "{}" )
  {
    qDebug() << "No keyboard profile data for" << profileId;
    return;
  }

  m_keyboardProfileDirty = false;
  QJsonDocument doc = QJsonDocument::fromJson( json.toUtf8() );

  // Parse as object first to check for top-level brightness
  int brightness = -1;
  QJsonArray statesArray;

  if ( doc.isObject() )
  {
    QJsonObject obj = doc.object();

    // Check for top-level brightness (new format)
    if ( obj.contains( "brightness" ) )
      brightness = obj["brightness"].toInt( -1 );

    // Get states array
    if ( obj.contains( "states" ) && obj["states"].isArray() )
      statesArray = obj["states"].toArray();
  }
  else if ( doc.isArray() )
  {
    statesArray = doc.array();
  }

  int effectiveBrightness = brightness;
  if ( !statesArray.isEmpty() )
  {
    bool hasPerKeyBrightness = false;
    int firstPerKeyBrightness = -1;
    for ( int i = 0; i < statesArray.size(); ++i )
    {
      if ( statesArray[i].isObject() )
      {
        QJsonObject st = statesArray[i].toObject();
        const int keyBr = st.contains( "brightness" ) ? st["brightness"].toInt( -1 ) : -1;
        if ( keyBr >= 0 )
        {
          hasPerKeyBrightness = true;
          if ( firstPerKeyBrightness < 0 )
            firstPerKeyBrightness = keyBr;
        }
        else if ( brightness >= 0 )
        {
          st["brightness"] = brightness;
          statesArray[i] = st;
        }
      }
    }
    if ( hasPerKeyBrightness && firstPerKeyBrightness >= 0 )
      effectiveBrightness = firstPerKeyBrightness;
    if ( statesArray.first().isObject() )
    {
      const QJsonObject first = statesArray.first().toObject();
      if ( first.contains( "red" ) && first.contains( "green" ) && first.contains( "blue" ) )
        m_singleZoneKeyboardColor = QColor(
          qBound( 0, first["red"].toInt(), 255 ),
          qBound( 0, first["green"].toInt(), 255 ),
          qBound( 0, first["blue"].toInt(), 255 ) );
    }
  }

  const quint64 gen = ++m_keyboardLightingGen;

  // Apply colors to keyboard visualizer using per-key brightness (matching uccd hardware state)
  const bool visualizerUpdated = !statesArray.isEmpty() && m_keyboardVisualizer;
  if ( visualizerUpdated )
  {
    const QSignalBlocker blocker( m_keyboardVisualizer );
    m_keyboardVisualizer->updateFromJSON( statesArray );
  }

  // Send the states to hardware, wrapped with the keyboard profile ID
  // so uccd can notify other clients about the profile selection change.
  if ( !statesArray.isEmpty() && !readOnlyPreview && m_UccdClient && m_UccdClient->isConnected() )
  {
    QJsonObject wrapper;
    wrapper[ "keyboardProfileId" ] = profileId;
    if ( brightness >= 0 )
      wrapper[ "brightness" ] = brightness;
    wrapper[ "states" ] = statesArray;
    QJsonDocument wrapperDoc( wrapper );
    m_UccdClient->setKeyboardBacklightAsync( wrapperDoc.toJson( QJsonDocument::Compact ).toStdString(), this,
      [this, gen]( bool ok, const QString &err ) {
        if ( m_closing || gen != m_keyboardLightingGen || !m_UccdClient || !m_UccdClient->isConnected() )
          return;
        if ( !ok )
        {
          statusBar()->showMessage(
            err.isEmpty() ? QStringLiteral( "Failed to apply keyboard profile" )
                          : QStringLiteral( "Failed to apply keyboard profile: %1" ).arg( err ),
            4000 );
          refreshKeyboardLightingState( true );
        }
      } );
  }

  // Update brightness slider and visualizer
  if ( effectiveBrightness >= 0 )
  {
    const int clampedBrightness = ( m_keyboardMaxBrightness > 0 )
        ? qBound( 0, effectiveBrightness, m_keyboardMaxBrightness )
        : qMax( 0, effectiveBrightness );
    qDebug() << "[KBD PROFILE] applying brightness:" << clampedBrightness
             << "slider max:" << ( m_keyboardBrightnessSlider ? m_keyboardBrightnessSlider->maximum() : -1 );
    if ( m_keyboardBrightnessSlider && !m_keyboardBrightnessSlider->isSliderDown() )
    {
      const QSignalBlocker blocker( m_keyboardBrightnessSlider );
      m_keyboardBrightnessSlider->setValue( clampedBrightness );
    }
    if ( m_keyboardVisualizer && !visualizerUpdated )
    {
      const QSignalBlocker blocker( m_keyboardVisualizer );
      m_keyboardVisualizer->setGlobalBrightness( clampedBrightness );
    }
  }
  updateKeyboardAppearanceLabels( true );

  // Update button states
  updateKeyboardProfileButtonStates();
}

void MainWindow::onCopyKeyboardProfileClicked()
{
  if ( readOnlyPreview || m_keyboardMutationOp.busy )
    return;
  if ( !m_UccdClient || !m_UccdClient->isConnected() )
    return;

  QString currentId = m_keyboardProfileCombo->currentData().toString();
  QString currentName = m_keyboardProfileCombo->currentText();

  // Strip " [Built-in]" suffix if present
  if ( currentName.endsWith(" [Built-in]") )
    currentName = currentName.left( currentName.size() - 11 ); // 11 is length of " [Built-in]"

  // Generate new name: "New {name}" with optional incrementing number
  QString baseName = QString("New %1").arg(currentName);
  QString name = baseName;
  int counter = 1;
  while ( m_keyboardProfileCombo->findText( name ) != -1 ) {
    name = QString("%1 %2").arg(baseName).arg(counter);
    counter++;
  }

  const quint64 saveGen = m_keyboardMutationOp.begin();
  updateKeyboardProfileButtonStates();

  const QString newId = QUuid::createUuid().toString( QUuid::WithoutBraces );
  auto finishCopy = [this, saveGen, newId, currentName, name]( const QString &json ) {
    if ( m_closing || !m_keyboardMutationOp.isCurrent( saveGen ) )
      return;
    if ( json.isEmpty() || json.trimmed() == QLatin1String( "{}" ) )
    {
      m_keyboardMutationOp.finish( saveGen );
      updateKeyboardProfileButtonStates();
      QMessageBox::warning( this, "Copy Failed", "Failed to copy keyboard profile." );
      return;
    }
    const quint64 lightingGenAtStart = m_keyboardLightingGen;
    m_profileManager->setKeyboardProfileAsync( newId, name, json, this,
      [this, saveGen, lightingGenAtStart, newId, currentName, name]( bool ok, const QString &err ) {
        if ( m_closing || !m_keyboardMutationOp.isCurrent( saveGen ) )
          return;
        m_keyboardMutationOp.finish( saveGen );
        if ( ok )
        {
          const bool lightingUnchanged = ( m_keyboardLightingGen == lightingGenAtStart );
          int newIdx = m_keyboardProfileCombo->findData( newId );
          if ( newIdx >= 0 && lightingUnchanged )
            m_keyboardProfileCombo->setCurrentIndex( newIdx );
          statusBar()->showMessage( QString("Keyboard profile '%1' copied to '%2'").arg(currentName, name) );
          updateKeyboardProfileButtonStates();
        }
        else
        {
          updateKeyboardProfileButtonStates();
          auto *warnBox = new QMessageBox(
            QMessageBox::Warning, "Copy Failed",
            err.isEmpty() ? QStringLiteral( "Failed to copy keyboard profile." )
                          : QStringLiteral( "Failed to copy keyboard profile: %1" ).arg( err ),
            QMessageBox::Ok, this );
          warnBox->setAttribute( Qt::WA_DeleteOnClose );
          warnBox->setTextFormat( Qt::PlainText );
          warnBox->open();
        }
      } );
  };

  // Get the profile data: for "Current" (empty ID), read the live keyboard state
  if ( currentId.isEmpty() )
  {
    if ( m_keyboardVisualizer )
    {
      QJsonObject wrapper;
      if ( m_keyboardBrightnessSlider )
        wrapper["brightness"] = m_keyboardBrightnessSlider->value();
      wrapper["states"] = m_keyboardVisualizer->getJSONState();
      finishCopy( QJsonDocument( wrapper ).toJson( QJsonDocument::Compact ) );
    }
    else
    {
      const quint64 gen = m_keyboardLightingGen;
      readUccdAsync( this, QStringLiteral( "GetKeyboardBacklightStatesJSON" ), {},
        [this, gen, saveGen, finishCopy]( std::optional< QVariant > states ) {
          if ( m_closing || !m_keyboardMutationOp.isCurrent( saveGen ) )
            return;
          if ( gen != m_keyboardLightingGen || !m_UccdClient || !m_UccdClient->isConnected() )
          {
            m_keyboardMutationOp.finish( saveGen );
            updateKeyboardProfileButtonStates();
            return;
          }
          QString json;
          if ( states )
          {
            QJsonDocument statesDoc = QJsonDocument::fromJson( states->toString().toUtf8() );
            if ( statesDoc.isArray() )
            {
              QJsonObject wrapper;
              if ( m_keyboardBrightnessSlider )
                wrapper["brightness"] = m_keyboardBrightnessSlider->value();
              wrapper["states"] = statesDoc.array();
              json = QJsonDocument( wrapper ).toJson( QJsonDocument::Compact );
            }
          }
          finishCopy( json );
        } );
    }
  }
  else
  {
    finishCopy( m_profileManager->getKeyboardProfile( currentId ) );
  }
}

void MainWindow::onSaveKeyboardProfileClicked()
{
  if ( readOnlyPreview || m_keyboardMutationOp.busy )
    return;
  if ( !m_UccdClient || !m_UccdClient->isConnected() )
    return;

  QString currentId = m_keyboardProfileCombo->currentData().toString();
  QString currentName = ( m_keyboardProfileCombo->lineEdit()
    ? m_keyboardProfileCombo->lineEdit()->text()
    : m_keyboardProfileCombo->currentText() ).trimmed();

  if ( currentName.isEmpty() )
    return;

  // If no existing profile is selected, create a new one with a fresh ID
  if ( currentId.isEmpty() )
    currentId = QUuid::createUuid().toString( QUuid::WithoutBraces );

  const quint64 saveGen = m_keyboardMutationOp.begin();
  updateKeyboardProfileButtonStates();

  auto finishSave = [this, saveGen, currentId, currentName]( const QString &json ) {
    if ( m_closing || !m_keyboardMutationOp.isCurrent( saveGen ) )
      return;
    if ( json.isEmpty() )
    {
      m_keyboardMutationOp.finish( saveGen );
      updateKeyboardProfileButtonStates();
      QMessageBox::warning( this, "Save Failed", "Unable to get current keyboard state." );
      return;
    }
    const quint64 lightingGenAtStart = m_keyboardLightingGen;
    m_profileManager->setKeyboardProfileAsync( currentId, currentName, json, this,
      [this, saveGen, lightingGenAtStart, currentId, currentName, json]( bool ok, const QString &err ) {
        if ( m_closing || !m_keyboardMutationOp.isCurrent( saveGen ) )
          return;
        m_keyboardMutationOp.finish( saveGen );
        if ( !ok )
        {
          updateKeyboardProfileButtonStates();
          auto *warnBox = new QMessageBox(
            QMessageBox::Warning, "Save Failed",
            err.isEmpty() ? QStringLiteral( "Failed to save keyboard profile." )
                          : QStringLiteral( "Failed to save keyboard profile: %1" ).arg( err ),
            QMessageBox::Ok, this );
          warnBox->setAttribute( Qt::WA_DeleteOnClose );
          warnBox->setTextFormat( Qt::PlainText );
          warnBox->open();
          return;
        }
        const bool lightingUnchanged = ( m_keyboardLightingGen == lightingGenAtStart );
        if ( lightingUnchanged )
          m_keyboardProfileDirty = false;

        // Select the saved profile (especially when newly created) without firing a duplicate apply
        if ( m_keyboardProfileCombo )
        {
          int savedIdx = m_keyboardProfileCombo->findData( currentId );
          if ( savedIdx < 0 )
          {
            reloadKeyboardProfiles();
            savedIdx = m_keyboardProfileCombo->findData( currentId );
          }
          if ( lightingUnchanged && savedIdx >= 0 && m_keyboardProfileCombo->currentIndex() != savedIdx )
          {
            const QSignalBlocker blocker( m_keyboardProfileCombo );
            m_keyboardProfileCombo->setCurrentIndex( savedIdx );
          }
        }
        updateKeyboardProfileButtonStates();

        // Apply the saved profile to hardware via SetKeyboardBacklightStatesJSON
        const QJsonDocument doc = QJsonDocument::fromJson( json.toUtf8() );
        QJsonObject wrapper = doc.isObject() ? doc.object() : QJsonObject{};
        wrapper[ QStringLiteral( "keyboardProfileId" ) ] = currentId;
        const QJsonArray states = wrapper[ QStringLiteral( "states" ) ].toArray();
        if ( lightingUnchanged && !states.isEmpty() )
        {
          if ( !m_UccdClient || !m_UccdClient->isConnected() )
          {
            statusBar()->showMessage( QString("Keyboard profile '%1' saved").arg(currentName) );
            return;
          }
          const std::string applyPayload = QJsonDocument( wrapper ).toJson( QJsonDocument::Compact ).toStdString();
          const quint64 gen = ++m_keyboardLightingGen;
          m_UccdClient->setKeyboardBacklightAsync( applyPayload, this,
            [this, gen, currentName]( bool applyOk, const QString &applyErr ) {
              if ( m_closing || gen != m_keyboardLightingGen || !m_UccdClient || !m_UccdClient->isConnected() )
                return;
              if ( applyOk )
              {
                statusBar()->showMessage( QString("Keyboard profile '%1' saved and applied").arg(currentName) );
              }
              else
              {
                statusBar()->showMessage(
                  applyErr.isEmpty()
                    ? QStringLiteral( "Keyboard profile '%1' saved, but failed to apply" ).arg( currentName )
                    : QStringLiteral( "Keyboard profile '%1' saved, but failed to apply: %2" ).arg( currentName, applyErr ),
                  4000 );
                refreshKeyboardLightingState( true );
              }
            } );
        }
        else
        {
          statusBar()->showMessage( QString("Keyboard profile '%1' saved").arg(currentName) );
        }
      } );
  };

  // Get current keyboard state (wrapped with brightness)
  if ( m_keyboardVisualizer )
  {
    QJsonObject wrapper;
    if ( m_keyboardBrightnessSlider )
      wrapper["brightness"] = m_keyboardBrightnessSlider->value();
    wrapper["states"] = m_keyboardVisualizer->getJSONState();
    finishSave( QJsonDocument( wrapper ).toJson( QJsonDocument::Compact ) );
  }
  else
  {
    const quint64 gen = m_keyboardLightingGen;
    readUccdAsync( this, QStringLiteral( "GetKeyboardBacklightStatesJSON" ), {},
      [this, gen, saveGen, finishSave]( std::optional< QVariant > states ) {
        if ( m_closing || !m_keyboardMutationOp.isCurrent( saveGen ) )
          return;
        if ( gen != m_keyboardLightingGen || !m_UccdClient || !m_UccdClient->isConnected() )
        {
          m_keyboardMutationOp.finish( saveGen );
          updateKeyboardProfileButtonStates();
          return;
        }
        QString json;
        if ( states )
        {
          QJsonDocument statesDoc = QJsonDocument::fromJson( states->toString().toUtf8() );
          if ( statesDoc.isArray() )
          {
            QJsonObject wrapper;
            if ( m_keyboardBrightnessSlider )
              wrapper["brightness"] = m_keyboardBrightnessSlider->value();
            wrapper["states"] = statesDoc.array();
            json = QJsonDocument( wrapper ).toJson( QJsonDocument::Compact );
          }
        }
        finishSave( json );
      } );
  }
}

void MainWindow::onRemoveKeyboardProfileClicked()
{
  if ( readOnlyPreview || !m_keyboardProfileCombo || !m_UccdClient || !m_UccdClient->isConnected() )
    return;

  QString currentId = m_keyboardProfileCombo->currentData().toString();
  if ( currentId.isEmpty() || m_keyboardMutationOp.busy )
    return;
  QString currentName = m_keyboardProfileCombo->currentText();

  // Check if any system profiles reference this keyboard profile
  QStringList referencingProfiles;
  auto checkProfiles = [&]( const QJsonArray &profiles ) {
    for ( const auto &p : profiles )
    {
      if ( !p.isObject() ) continue;
      QJsonObject obj = p.toObject();
      QString name = obj["name"].toString();
      QString ref = obj["selectedKeyboardProfile"].toString();
      if ( ref == currentId || ref == currentName )
        referencingProfiles << name;
    }
  };
  checkProfiles( m_profileManager->defaultProfilesData() );
  checkProfiles( m_profileManager->customProfilesData() );

  // Build confirmation message
  QString confirmMessage;
  if ( !referencingProfiles.isEmpty() )
  {
    confirmMessage = QString( "The keyboard profile '%1' is referenced by the following system profiles:\n\n" ).arg( currentName );
    for ( const QString &name : referencingProfiles )
      confirmMessage += QString( "  - %1\n" ).arg( name );
    confirmMessage += "\nAre you sure you want to remove this keyboard profile?";
  }
  else
  {
    confirmMessage = QString( "Are you sure you want to remove the keyboard profile '%1'?" ).arg( currentName );
  }

  // Confirm deletion
  QPointer< MainWindow > self( this );
  QMessageBox msgBox( QMessageBox::Question, "Remove Keyboard Profile", confirmMessage,
                      QMessageBox::Yes | QMessageBox::No, nullptr );
  msgBox.setTextFormat( Qt::PlainText );
  QMessageBox::StandardButton reply = static_cast< QMessageBox::StandardButton >( msgBox.exec() );

  if ( !self || m_closing )
    return;

  if ( reply == QMessageBox::Yes )
  {
    if ( m_keyboardMutationOp.busy || !m_UccdClient || !m_UccdClient->isConnected()
         || !m_keyboardProfileCombo || m_keyboardProfileCombo->count() <= 1
         || m_keyboardProfileCombo->findData( currentId ) < 0 )
      return;
    const quint64 deleteGen = m_keyboardMutationOp.begin();
    updateKeyboardProfileButtonStates();
    m_profileManager->deleteKeyboardProfileAsync( currentId, this,
      [this, deleteGen, currentName]( bool ok, const QString &err ) {
        if ( m_closing || !m_keyboardMutationOp.isCurrent( deleteGen ) )
          return;
        m_keyboardMutationOp.finish( deleteGen );
        if ( !ok )
        {
          updateKeyboardProfileButtonStates();
          auto *warnBox = new QMessageBox(
            QMessageBox::Warning, "Remove Failed",
            err.isEmpty() ? QStringLiteral( "Failed to remove custom keyboard profile." )
                          : QStringLiteral( "Failed to remove custom keyboard profile: %1" ).arg( err ),
            QMessageBox::Ok, this );
          warnBox->setAttribute( Qt::WA_DeleteOnClose );
          warnBox->setTextFormat( Qt::PlainText );
          warnBox->open();
          return;
        }
        QString newId = m_keyboardProfileCombo->currentData().toString();
        if ( !newId.isEmpty() )
          onKeyboardProfileChanged( newId );

        statusBar()->showMessage( QString("Keyboard profile '%1' removed").arg(currentName) );
        updateKeyboardProfileButtonStates();
      } );
  }
}
} // namespace ucc