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

#include "KeyboardVisualizerWidget.hpp"
#include "FluentTheme.hpp"
#include <QVBoxLayout>
#include <QPushButton>
#include <QLabel>
#include <QColorDialog>
#include <QApplication>
#include <QFile>
#include <QFocusEvent>
#include <QHideEvent>
#include <QMouseEvent>
#include <QThread>
#include <QVector>
#include <algorithm>
#include <memory>
#include "DetectLayout.hpp"
#include "AssignKeyZones.hpp"

namespace ucc
{

KeyboardVisualizerWidget::KeyboardVisualizerWidget( int zones, int maxBrightness, QWidget *parent,
                                                    bool calibratedLayout, const QJsonArray &ledIds )
  : QWidget( parent )
  , m_zones( std::max( 0, zones ) )
  , m_maxBrightness( maxBrightness )
  , m_calibratedLayout( calibratedLayout )
  , m_ledIds( ledIds )
{
  const bool zonedLayout = !m_calibratedLayout && m_zones < 126;

  // Initialize immediately with US layout (for per-key keyboards) or zone labels (for zoned keyboards)
  // so widget construction never blocks on subprocesses.
  if ( !zonedLayout )
    m_zoneMappings = assignKeyZones( QStringLiteral( "us" ) );

  // Initialize m_keys with default entries for all zones
  m_keys.resize( m_zones );
  m_keyButtons.reserve( m_zones );
  m_zoneToButton.reserve( m_zones );
  for ( int i = 0; i < m_zones; ++i )
  {
    m_keys[i].zoneId = i;
    m_keys[i].label = zonedLayout ? QString( "Zone %1" ).arg( i + 1 ) : QString( "Zone %1" ).arg( i );
    if ( zonedLayout )
      m_zoneMappings[i] = m_keys[i].label;
    m_keys[i].color = Qt::white;
    m_keys[i].brightness = m_maxBrightness;
  }

  setupKeyboardLayout();
  if (auto *themeEvents = FluentTheme::events())
    connect(themeEvents,&FluentTheme::ThemeEvents::changed,this,[this]{
      setUpdatesEnabled(false);
      for(auto *button:m_keyButtons) {
        if (!button) continue;
        const int zone=button->property("zoneId").toInt();
        if(zone>=0 && zone<static_cast<int>(m_keys.size()))
          updateKeyAppearance(button,m_keys[zone].color,m_keys[zone].brightness);
      }
      setUpdatesEnabled(true);
    });

  // Initialize color dialog
  m_colorDialog = new QColorDialog( this );
  m_colorDialog->setOption( QColorDialog::ShowAlphaChannel, false );
  m_colorDialog->setOption( QColorDialog::DontUseNativeDialog, true );

  connect( m_colorDialog, &QColorDialog::colorSelected, this, &KeyboardVisualizerWidget::onColorChanged );

  if ( !calibratedLayout && !zonedLayout )
  {
    auto detectedLayout = std::make_shared< QString >();
    m_layoutThread = QThread::create( [detectedLayout]() {
      if ( QThread::currentThread() && QThread::currentThread()->isInterruptionRequested() )
        return;
      *detectedLayout = detectKeyboardLayout();
    } );
    connect( m_layoutThread, &QThread::finished, this, [this, detectedLayout]() {
      const QString detected = *detectedLayout;
      if ( !detected.isEmpty() && detected != QLatin1String( "us" ) )
      {
        m_zoneMappings = assignKeyZones( detected );
        for ( int i = 0; i < static_cast< int >( m_keys.size() ); ++i )
          m_keys[i].label = getKeyLabel( i );
        for ( auto *button : m_keyButtons )
        {
          if ( !button ) continue;
          const int zone = button->property( "zoneId" ).toInt();
          button->setText( getKeyLabel( zone ) );
        }
      }
      m_layoutThread = nullptr;
    } );
    connect( m_layoutThread, &QThread::finished, m_layoutThread, &QObject::deleteLater );
    m_layoutThread->start();
  }
}

KeyboardVisualizerWidget::~KeyboardVisualizerWidget()
{
  releaseShiftGrab();
  if ( m_layoutThread )
  {
    QThread *thread = m_layoutThread.data();
    thread->disconnect( this );
    thread->requestInterruption();
    thread->wait();
    delete thread;
    m_layoutThread = nullptr;
  }
}

void KeyboardVisualizerWidget::setupKeyboardLayout()
{
  QVBoxLayout *mainLayout = new QVBoxLayout( this );
  mainLayout->setContentsMargins( 0, 0, 0, 0 );

  // Create scroll area for large keyboards
  m_scrollArea = new QScrollArea( this );
  m_scrollArea->setWidgetResizable( true );
  m_scrollArea->setHorizontalScrollBarPolicy( Qt::ScrollBarAsNeeded );
  m_scrollArea->setVerticalScrollBarPolicy( Qt::ScrollBarAsNeeded );

  m_keyboardWidget = new QWidget();
  m_layout = new QGridLayout( m_keyboardWidget );
  m_layout->setSpacing(4);
  m_layout->setContentsMargins(0,0,0,0);

  if ( m_calibratedLayout )
  {
    QFile file(":/keyboard/frixit-layout.json");
    if (file.open(QIODevice::ReadOnly)) {
      QJsonParseError parseErr;
      const auto doc = QJsonDocument::fromJson(file.readAll(), &parseErr);
      const auto keys = (parseErr.error == QJsonParseError::NoError && doc.isObject())
        ? doc.object()["keys"].toArray()
        : QJsonArray();
      if (!keys.isEmpty()) {
        QHash<int, int> ledToZone;
        if (!m_ledIds.isEmpty()) {
          ledToZone.reserve(m_ledIds.size());
          for (qsizetype i = 0; i < m_ledIds.size(); ++i) {
            const int id = m_ledIds[i].toInt(-1);
            if (id >= 0 && !ledToZone.contains(id))
              ledToZone.insert(id, static_cast<int>(i));
          }
        }
        int added = 0;
        for (const auto &value : keys) {
          const auto key = value.toObject();
          const int led = key["led"].toInt(-1);
          if (led < 0) continue;
          const int zone = m_ledIds.isEmpty() ? led : ledToZone.value(led, -1);
          if (zone < 0 || zone >= m_zones) continue;
          const auto label = key["label"].toString();
          m_zoneMappings[zone] = label;
          const int row = qMax(0, qRound(key["y"].toDouble()*4));
          const int col = qMax(0, qRound(key["x"].toDouble()*4));
          createKeyButton(zone, label, row, col,
                          qMax(1,qRound(key["width"].toDouble()*4)),
                          qMax(1,qRound(key["height"].toDouble()*4)));
          if (auto *item = (m_layout->count() > 0) ? m_layout->itemAt(m_layout->count()-1) : nullptr) {
            if (auto *button = qobject_cast<QPushButton *>(item->widget())) {
              button->setProperty("ledId", led);
              button->setProperty("physicalLabel", key["tooltip"].toString(label));
              button->setToolTip(QString("LED #%1 — %2").arg(led).arg(key["tooltip"].toString(label)));
            }
          }
          ++added;
        }
        if (added > 0) {
          for (int column = 0; column < m_layout->columnCount(); ++column)
            m_layout->setColumnStretch(column, 1);
          m_scrollArea->setWidget(m_keyboardWidget);
          mainLayout->addWidget(m_scrollArea);
          auto *instructions = new QLabel("Click a key to choose its color. Hold Shift and drag to select several keys; Ctrl-click also selects multiple keys.");
          instructions->setObjectName("muted");
          instructions->setWordWrap(true);
          mainLayout->addWidget(instructions);
          return;
        }
      }
    }
  }

  // Multi-zone keyboards (e.g. 3/4-zone): build a clean grid of m_zones buttons with valid zone IDs
  if ( m_zones < 126 )
  {
    const int cols = ( m_zones <= 4 ) ? qMax( 1, m_zones ) : ( m_zones <= 12 ? 4 : 8 );
    for ( int i = 0; i < m_zones; ++i )
    {
      if ( m_calibratedLayout )
      {
        const QString zoneLabel = QString( "Zone %1" ).arg( i + 1 );
        m_zoneMappings[i] = zoneLabel;
        if ( i < static_cast< int >( m_keys.size() ) )
          m_keys[i].label = zoneLabel;
      }
      const int row = i / cols;
      const int col = i % cols;
      createKeyButton( i, getKeyLabel( i ), row, col );
    }
    for ( int col = 0; col < cols; ++col )
      m_layout->setColumnStretch( col, 1 );

    m_scrollArea->setWidget( m_keyboardWidget );
    mainLayout->addWidget( m_scrollArea );

    QLabel *instructions = new QLabel( "Click on a zone to select and change its color. Hold Shift and drag or Ctrl-click to select multiple zones. Use global controls for all zones." );
    instructions->setObjectName( "muted" );
    instructions->setWordWrap( true );
    mainLayout->addWidget( instructions );
    return;
  }

  // Create a realistic German QWERTZ keyboard layout
  // Row 0: Esc + F1-F12 + PrintScreen + Insert + Delete
  createKeyButton( 105, getKeyLabel(105), 0, 0 );  // Esc
  for ( int i = 0; i < 12; ++i )
  {
    createKeyButton( 106 + i, getKeyLabel(106 + i), 0, i + 1 );  // F1-F12
  }
  createKeyButton( 118, getKeyLabel(118), 0, 13 ); // PrintScreen
  createKeyButton( 119, getKeyLabel(119), 0, 14 ); // Insert
  createKeyButton( 120, getKeyLabel(120), 0, 15 ); // Delete
  createKeyButton( 121, getKeyLabel(121), 0, 16 ); // Home
  createKeyButton( 122, getKeyLabel(122), 0, 17 ); // End
  createKeyButton( 123, getKeyLabel(123), 0, 18 ); // Page Up
  createKeyButton( 124, getKeyLabel(124), 0, 19 ); // Page Down

  // Row 1: ^ 1 2 3 4 5 6 7 8 9 0 ss ' + Backspace
  createKeyButton( 84, getKeyLabel(84), 1, 0 );   // ^
  for ( int i = 0; i < 12; ++i )
  {
    createKeyButton( 85 + i, getKeyLabel(85 + i), 1, i + 1 );  // 1-0 ss '
  }
  createKeyButton( 98, getKeyLabel(98), 1, 13, 2, 1 );  // Backspace (wider)

  // Row 2: Tab + q w e r t z u i o p u umlaut +
  createKeyButton( 63, getKeyLabel(63), 2, 0, 2, 1 );  // Tab (wider)
  createKeyButton( 65, getKeyLabel(65), 2, 2 );  // q
  createKeyButton( 66, getKeyLabel(66), 2, 3 );  // w
  createKeyButton( 67, getKeyLabel(67), 2, 4 );  // e
  createKeyButton( 68, getKeyLabel(68), 2, 5 );  // r
  createKeyButton( 69, getKeyLabel(69), 2, 6 );  // t
  createKeyButton( 70, getKeyLabel(70), 2, 7 );  // z
  createKeyButton( 71, getKeyLabel(71), 2, 8 );  // u
  createKeyButton( 72, getKeyLabel(72), 2, 9 );  // i
  createKeyButton( 73, getKeyLabel(73), 2, 10 ); // o
  createKeyButton( 74, getKeyLabel(74), 2, 11 ); // p
  createKeyButton( 75, getKeyLabel(75), 2, 12 ); // u umlaut
  createKeyButton( 76, getKeyLabel(76), 2, 13 ); // +

  // Row 3: Caps + a s d f g h j k l o umlaut a umlaut # + Enter
  createKeyButton( 42, getKeyLabel(42), 3, 0, 2, 1 );  // Caps Lock (wider)
  createKeyButton( 44, getKeyLabel(44), 3, 2 );  // a
  createKeyButton( 45, getKeyLabel(45), 3, 3 );  // s
  createKeyButton( 46, getKeyLabel(46), 3, 4 );  // d
  createKeyButton( 47, getKeyLabel(47), 3, 5 );  // f
  createKeyButton( 48, getKeyLabel(48), 3, 6 );  // g
  createKeyButton( 49, getKeyLabel(49), 3, 7 );  // h
  createKeyButton( 50, getKeyLabel(50), 3, 8 );  // j
  createKeyButton( 51, getKeyLabel(51), 3, 9 );  // k
  createKeyButton( 52, getKeyLabel(52), 3, 10 ); // l
  createKeyButton( 53, getKeyLabel(53), 3, 11 ); // o umlaut
  createKeyButton( 54, getKeyLabel(54), 3, 12 ); // a umlaut
  createKeyButton( 55, getKeyLabel(55), 3, 13 ); // #
  createKeyButton( 77, getKeyLabel(77), 2, 14, 1, 2 );  // Enter (taller, spans 2 cols)

  // Row 4: Left Shift + < y x c v b n m , . - + Right Shift
  createKeyButton( 22, getKeyLabel(22), 4, 0, 1, 1 );  // Left Shift
  createKeyButton( 23, getKeyLabel(23), 4, 1 );  // <
  createKeyButton( 24, getKeyLabel(24), 4, 2 );  // y
  createKeyButton( 25, getKeyLabel(25), 4, 3 );  // x
  createKeyButton( 26, getKeyLabel(26), 4, 4 );  // c
  createKeyButton( 27, getKeyLabel(27), 4, 5 );  // v
  createKeyButton( 28, getKeyLabel(28), 4, 6 );  // b
  createKeyButton( 29, getKeyLabel(29), 4, 7 );  // n
  createKeyButton( 30, getKeyLabel(30), 4, 8 );  // m
  createKeyButton( 31, getKeyLabel(31), 4, 9 ); // ,
  createKeyButton( 32, getKeyLabel(32), 4, 10 ); // .
  createKeyButton( 33, getKeyLabel(33), 4, 11 ); // -
  createKeyButton( 35, getKeyLabel(35), 4, 12, 3, 1 );  // Right Shift (wider)

  // Row 5: Left Ctrl + Fn + Left Win + Left Alt + Space + Right Alt + Right Win + Menu + Right Ctrl
  createKeyButton( 0, getKeyLabel(0), 5, 0 );    // Left Ctrl
  createKeyButton( 2, getKeyLabel(2), 5, 1 );    // Fn
  createKeyButton( 3, getKeyLabel(3), 5, 2 );    // Left Windows
  createKeyButton( 4, getKeyLabel(4), 5, 3 );    // Left Alt
  createKeyButton( 7, getKeyLabel(7), 5, 4, 5, 1 );  // Space bar (much wider to fill gap)
  createKeyButton( 10, getKeyLabel(10), 5, 9 );   // Right Alt
  createKeyButton( 12, getKeyLabel(12), 5, 10 );  // Right Ctrl

  // Numpad (right side) - moved up one row
  createKeyButton( 99, getKeyLabel(99), 1, 16 );  // Num Lock
  createKeyButton( 100, getKeyLabel(100), 1, 17 ); // Numpad /
  createKeyButton( 101, getKeyLabel(101), 1, 18 ); // Numpad *
  createKeyButton( 102, getKeyLabel(102), 1, 19 ); // Numpad -

  createKeyButton( 78, getKeyLabel(78), 2, 16 );  // Numpad 7
  createKeyButton( 79, getKeyLabel(79), 2, 17 );  // Numpad 8
  createKeyButton( 80, getKeyLabel(80), 2, 18 );  // Numpad 9
  createKeyButton( 81, getKeyLabel(81), 2, 19, 1, 2 ); // Numpad + (taller)

  createKeyButton( 57, getKeyLabel(57), 3, 16 );  // Numpad 4
  createKeyButton( 58, getKeyLabel(58), 3, 17 );  // Numpad 5
  createKeyButton( 59, getKeyLabel(59), 3, 18 );  // Numpad 6

  createKeyButton( 36, getKeyLabel(36), 4, 16 );  // Numpad 1
  createKeyButton( 37, getKeyLabel(37), 4, 17 );  // Numpad 2
  createKeyButton( 38, getKeyLabel(38), 4, 18 );  // Numpad 3
  createKeyButton( 39, getKeyLabel(39), 4, 19, 1, 2 ); // Numpad Enter (taller)

  createKeyButton( 16, getKeyLabel(16), 5, 16, 2, 1 ); // Numpad 0 (wider)
  createKeyButton( 17, getKeyLabel(17), 5, 18 );  // Numpad ,

  // Navigation keys (arrow keys under right shift)
  createKeyButton( 14, getKeyLabel(14), 5, 13 );  // Up Arrow
  createKeyButton( 13, getKeyLabel(13), 6, 12 );  // Left Arrow
  createKeyButton( 18, getKeyLabel(18), 6, 13 );  // Down Arrow
  createKeyButton( 15, getKeyLabel(15), 6, 14 );  // Right Arrow

  m_scrollArea->setWidget( m_keyboardWidget );
  mainLayout->addWidget( m_scrollArea );

  // Instructions label
  QLabel *instructions = new QLabel( "Click on keys to select and change their color. Hold Ctrl to select multiple keys. Use global controls for all keys." );
  instructions->setObjectName("muted");
  instructions->setWordWrap( true );
  mainLayout->addWidget( instructions );
}

void ucc::KeyboardVisualizerWidget::createKeyButton( int zoneId, const QString &label, int row, int col, int width, int height )
{
  QPushButton *button = new QPushButton( label );
  const double cellSize = m_calibratedLayout ? 6.25 : 25.0;
  button->setMinimumSize(qRound(cellSize * width), qRound(cellSize * height));
  button->setSizePolicy( QSizePolicy::Expanding, QSizePolicy::Expanding );
  button->setProperty( "zoneId", zoneId );
  button->installEventFilter(this);
  button->setMouseTracking(true);

  // Default white color with full brightness
  updateKeyAppearance( button, Qt::white, m_maxBrightness );

  // Update key info (m_keys is already initialized)
  if ( zoneId >= 0 && zoneId < static_cast< int >( m_keys.size() ) )
  {
    m_keys[zoneId].label = label;
    m_keys[zoneId].color = Qt::white;
    m_keys[zoneId].brightness = m_maxBrightness;
  }

  connect( button, &QPushButton::clicked, this, &KeyboardVisualizerWidget::onKeyClicked );

  m_keyButtons.append( button );
  m_zoneToButton.insert( zoneId, button );
  m_layout->addWidget( button, row, col, height, width );
}

void KeyboardVisualizerWidget::releaseShiftGrab()
{
  m_shiftSelecting = false;
  if ( m_mouseGrabButton )
  {
    m_mouseGrabButton->releaseMouse();
    m_mouseGrabButton = nullptr;
  }
}

void KeyboardVisualizerWidget::hideEvent( QHideEvent *event )
{
  releaseShiftGrab();
  QWidget::hideEvent( event );
}

void KeyboardVisualizerWidget::focusOutEvent( QFocusEvent *event )
{
  releaseShiftGrab();
  QWidget::focusOutEvent( event );
}

void KeyboardVisualizerWidget::changeEvent( QEvent *event )
{
  if ( event )
  {
    if ( event->type() == QEvent::WindowDeactivate || event->type() == QEvent::ActivationChange )
      releaseShiftGrab();
    else if ( event->type() == QEvent::EnabledChange && !isEnabled() )
    {
      releaseShiftGrab();
      if ( m_colorDialog )
        m_colorDialog->hide();
    }
  }
  QWidget::changeEvent( event );
}

void KeyboardVisualizerWidget::selectButton(QPushButton *button, bool toggle)
{
  if (!button) return;
  const int zoneId = button->property("zoneId").toInt();
  const bool wasSelected = m_selectedButtons.contains(button);
  if (toggle && wasSelected) {
    m_selectedZoneIds.remove(zoneId);
    m_selectedButtons.remove(button);
  } else if (!wasSelected) {
    m_selectedZoneIds.insert(zoneId);
    m_selectedButtons.insert(button);
  } else {
    // Already selected during a Shift-drag move: nothing changed.
    return;
  }
  if (zoneId >= 0 && zoneId < static_cast<int>(m_keys.size()))
    updateKeyAppearance(button, m_keys[zoneId].color, m_keys[zoneId].brightness);
  emit keySelected(zoneId);
}

void KeyboardVisualizerWidget::showSelectionColorDialog()
{
  if (m_selectedZoneIds.isEmpty()) return;
  const int first = *m_selectedZoneIds.begin();
  if (first < 0 || first >= static_cast<int>(m_keys.size())) return;
  m_colorDialog->setCurrentColor(m_keys[first].color);
  m_colorDialog->show();
}

bool KeyboardVisualizerWidget::eventFilter(QObject *object, QEvent *event)
{
  auto *button = qobject_cast<QPushButton *>(object);
  if (!button) return QWidget::eventFilter(object,event);
  if (event->type() == QEvent::WindowDeactivate ||
      event->type() == QEvent::Hide ||
      event->type() == QEvent::FocusOut) {
    if (m_shiftSelecting || m_mouseGrabButton)
      releaseShiftGrab();
    return QWidget::eventFilter(object, event);
  }
  if (event->type() == QEvent::MouseButtonPress) {
    auto *mouse = static_cast<QMouseEvent *>(event);
    if (mouse->button() == Qt::LeftButton && (mouse->modifiers() & Qt::ShiftModifier)) {
      releaseShiftGrab();
      m_shiftSelecting = true;
      m_mouseGrabButton = button;
      selectButton(button,true);
      button->grabMouse();
      return true;
    }
  } else if (event->type() == QEvent::MouseMove && m_shiftSelecting) {
    auto *mouse = static_cast<QMouseEvent *>(event);
    if (!(mouse->buttons() & Qt::LeftButton)) {
      releaseShiftGrab();
      return false;
    }
    if (auto *hovered = qobject_cast<QPushButton *>(m_keyboardWidget->childAt(
          m_keyboardWidget->mapFromGlobal(mouse->globalPosition().toPoint()))))
      selectButton(hovered,false);
    return true;
  } else if (event->type() == QEvent::MouseButtonRelease && m_shiftSelecting) {
    auto *mouse = static_cast<QMouseEvent *>(event);
    if (mouse->button() == Qt::LeftButton) {
      releaseShiftGrab();
      showSelectionColorDialog();
      return true;
    }
  }
  return QWidget::eventFilter(object,event);
}

void KeyboardVisualizerWidget::onKeyClicked()
{
  auto *button = qobject_cast<QPushButton *>(sender());
  if (!button) return;
  const bool multiple = QApplication::keyboardModifiers() & (Qt::ControlModifier | Qt::ShiftModifier);
  if (!multiple) {
    const QSet<QPushButton *> previouslySelected = m_selectedButtons;
    m_selectedZoneIds.clear();
    m_selectedButtons.clear();
    const bool batch = previouslySelected.size() > 1 && updatesEnabled();
    if (batch)
      setUpdatesEnabled(false);
    for (QPushButton *prev : previouslySelected) {
      if (!prev || prev == button) continue;
      const int zone = prev->property("zoneId").toInt();
      if (zone >= 0 && zone < static_cast<int>(m_keys.size()))
        updateKeyAppearance(prev, m_keys[zone].color, m_keys[zone].brightness);
    }
    selectButton(button,true);
    if (batch)
      setUpdatesEnabled(true);
  } else {
    selectButton(button,true);
  }
  showSelectionColorDialog();
}

void ucc::KeyboardVisualizerWidget::onColorChanged( const QColor &color )
{
  if ( !isEnabled() )
    return;
  bool anyChanged = false;
  const bool batch = m_selectedZoneIds.size() > 1 && updatesEnabled();
  if ( batch )
    setUpdatesEnabled( false );
  for ( int zoneId : m_selectedZoneIds )
  {
    if ( zoneId >= 0 && zoneId < static_cast< int >( m_keys.size() ) )
    {
      if ( m_keys[zoneId].color == color )
        continue;
      m_keys[zoneId].color = color;
      anyChanged = true;
      if ( QPushButton *button = m_zoneToButton.value( zoneId, nullptr ) )
        updateKeyAppearance( button, color, m_keys[zoneId].brightness );
    }
  }
  if ( batch )
    setUpdatesEnabled( true );
  if ( anyChanged )
    emit colorsChanged();
}

void ucc::KeyboardVisualizerWidget::updateKeyAppearance( QPushButton *button, const QColor &color, int brightness )
{
  QColor adjustedColor = applyBrightness( color, brightness );
  const auto &c = FluentTheme::colors();
  const double ratio = ( m_maxBrightness > 0 )
      ? std::clamp( static_cast<double>( brightness ) / static_cast<double>( m_maxBrightness ), 0.0, 1.0 )
      : 1.0;
  const bool lit = ( brightness > 0 ) && ( color.red() > 0 || color.green() > 0 || color.blue() > 0 );
  QColor fill = c.inset;
  QColor textColor = c.text;
  QColor edge = c.border;
  QColor hoverFill = c.hover;
  if ( lit )
  {
    // Preserve hardware hue & saturation across both Light and Dark themes so key colors match the physical LEDs
    const double visualIntensity = 0.60 + 0.40 * ratio;
    const double weight = 0.88 * visualIntensity;
    auto blendChannel = [weight]( int baseCh, int ledCh ) {
      return std::clamp( qRound( baseCh * ( 1.0 - weight ) + ledCh * weight ), 0, 255 );
    };
    fill = QColor( blendChannel( c.inset.red(), color.red() ),
                   blendChannel( c.inset.green(), color.green() ),
                   blendChannel( c.inset.blue(), color.blue() ) );
    const double luma = 0.299 * fill.red() + 0.587 * fill.green() + 0.114 * fill.blue();
    textColor = ( luma > 148.0 ) ? QColor( "#181B22" ) : QColor( "#F8FAFC" );
    edge = FluentTheme::isDark() ? fill.lighter( 130 ) : fill.darker( 125 );
    hoverFill = ( luma > 148.0 ) ? fill.darker( 108 ) : fill.lighter( 116 );
  }
  const QString border = m_selectedButtons.contains(button)
      ? QStringLiteral("2px solid ") + c.accent.name()
      : QStringLiteral("1px solid ") + edge.name();
  const QString style = QStringLiteral("QPushButton {background-color: %1; color: %2; border: %3; border-radius: 4px; padding: 2px;} QPushButton:hover {background-color: %4;}")
      .arg(fill.name(), textColor.name(), border, hoverFill.name());
  const QVariant ledProp = button->property("ledId");
  const QString tooltip = ledProp.isValid()
      ? QStringLiteral("LED #%1 — %2 · %3").arg(ledProp.toInt())
          .arg(button->property("physicalLabel").toString(), adjustedColor.name())
      : QStringLiteral("%1 · %2").arg(button->text(), adjustedColor.name());
  if ( button->toolTip() != tooltip )
    button->setToolTip( tooltip );
  if ( button->styleSheet() != style )
    button->setStyleSheet( style );
}

QColor ucc::KeyboardVisualizerWidget::applyBrightness( const QColor &color, int brightness ) const
{
  // Scale brightness relative to hardware max (clamped to [0, m_maxBrightness])
  const int clampedBrightness = ( m_maxBrightness > 0 ) ? qBound( 0, brightness, m_maxBrightness ) : 0;
  const double factor = ( m_maxBrightness > 0 ) ? static_cast< double >( clampedBrightness ) / m_maxBrightness : 1.0;

  int r = std::clamp( static_cast< int >( color.red() * factor ), 0, 255 );
  int g = std::clamp( static_cast< int >( color.green() * factor ), 0, 255 );
  int b = std::clamp( static_cast< int >( color.blue() * factor ), 0, 255 );

  return QColor( r, g, b );
}

void ucc::KeyboardVisualizerWidget::updateFromJSON( const QJsonArray &states, int overrideBrightness )
{
  const int limit = qMin( static_cast< int >( states.size() ), static_cast< int >( m_keys.size() ) );
  const int maxBrightness = std::max( 0, m_maxBrightness );
  const int clampedOverride = ( overrideBrightness >= 0 ) ? std::clamp( overrideBrightness, 0, maxBrightness ) : -1;
  QVector< bool > changed( static_cast< int >( m_keys.size() ), false );
  bool anyChanged = false;
  for ( int i = 0; i < limit; ++i )
  {
    const QJsonObject state = states[i].toObject();
    const int r = std::clamp( state["red"].toInt(), 0, 255 );
    const int g = std::clamp( state["green"].toInt(), 0, 255 );
    const int b = std::clamp( state["blue"].toInt(), 0, 255 );
    const QColor color( r, g, b );
    const int brightness = ( clampedOverride >= 0 )
        ? clampedOverride
        : std::clamp( state["brightness"].toInt(), 0, maxBrightness );
    if ( m_keys[i].color != color || m_keys[i].brightness != brightness )
    {
      m_keys[i].color = color;
      m_keys[i].brightness = brightness;
      changed[i] = true;
      anyChanged = true;
    }
  }
  if ( clampedOverride >= 0 )
  {
    for ( int i = limit; i < static_cast< int >( m_keys.size() ); ++i )
    {
      if ( m_keys[i].brightness != clampedOverride )
      {
        m_keys[i].brightness = clampedOverride;
        changed[i] = true;
        anyChanged = true;
      }
    }
  }
  if ( !anyChanged )
    return;

  setUpdatesEnabled( false );
  for ( QPushButton *button : m_keyButtons )
  {
    if ( !button ) continue;
    const int zoneId = button->property( "zoneId" ).toInt();
    if ( zoneId >= 0 && zoneId < changed.size() && changed[zoneId] )
      updateKeyAppearance( button, m_keys[zoneId].color, m_keys[zoneId].brightness );
  }
  setUpdatesEnabled( true );
}

QJsonArray ucc::KeyboardVisualizerWidget::getJSONState() const
{
  QJsonArray states;
  for ( const auto &key : m_keys )
  {
    QJsonObject state;
    state["mode"] = 0;  // Static mode
    state["brightness"] = key.brightness;
    state["red"] = key.color.red();
    state["green"] = key.color.green();
    state["blue"] = key.color.blue();
    states.append( state );
  }
  return states;
}

std::optional<QColor> ucc::KeyboardVisualizerWidget::uniformColor() const
{
  if ( m_keys.empty() )
    return std::nullopt;
  const QColor &first = m_keys.front().color;
  const QRgb firstRgb = first.rgb();
  for ( size_t i = 1; i < m_keys.size(); ++i )
  {
    if ( m_keys[i].color.rgb() != firstRgb )
      return std::nullopt;
  }
  return first;
}

void ucc::KeyboardVisualizerWidget::setGlobalBrightness( int brightness )
{
  const int clamped = ( m_maxBrightness > 0 ) ? qBound( 0, brightness, m_maxBrightness ) : qMax( 0, brightness );
  bool anyChanged = false;
  for ( auto &key : m_keys )
  {
    if ( key.brightness != clamped )
    {
      key.brightness = clamped;
      anyChanged = true;
    }
  }
  if ( anyChanged )
  {
    setUpdatesEnabled( false );
    for ( QPushButton *button : m_keyButtons )
    {
      if ( !button ) continue;
      const int zoneId = button->property( "zoneId" ).toInt();
      if ( zoneId >= 0 && zoneId < static_cast< int >( m_keys.size() ) )
        updateKeyAppearance( button, m_keys[zoneId].color, clamped );
    }
    setUpdatesEnabled( true );
  }

  if ( anyChanged )
    emit colorsChanged();
}

void ucc::KeyboardVisualizerWidget::setGlobalColor( const QColor &color )
{
  bool anyChanged = false;
  for ( auto &key : m_keys )
  {
    if ( key.color != color )
    {
      key.color = color;
      anyChanged = true;
    }
  }
  if ( anyChanged )
  {
    setUpdatesEnabled( false );
    for ( QPushButton *button : m_keyButtons )
    {
      if ( !button ) continue;
      const int zoneId = button->property( "zoneId" ).toInt();
      if ( zoneId >= 0 && zoneId < static_cast< int >( m_keys.size() ) )
        updateKeyAppearance( button, color, m_keys[zoneId].brightness );
    }
    setUpdatesEnabled( true );
  }

  if ( anyChanged )
    emit colorsChanged();
}

QString KeyboardVisualizerWidget::getKeyLabel( int zoneId ) const
{
  return m_zoneMappings.value( zoneId, QString( "Zone %1" ).arg( zoneId ) );
}

} // namespace ucc
