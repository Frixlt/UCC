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

#pragma once

#include <QWidget>
#include <QGridLayout>
#include <QPushButton>
#include <QPointer>
#include <QColor>
#include <QColorDialog>
#include <QLabel>
#include <QScrollArea>
#include <QJsonArray>
#include <QJsonObject>
#include <QJsonDocument>
#include <QSet>
#include <QMap>
#include <QHash>
#include <QVector>
#include <QThread>
#include <vector>
#include <map>

namespace ucc
{

/**
 * @brief Structure representing a keyboard key
 */
struct KeyboardKey
{
  int zoneId = -1;
  QString label;
  QRect geometry;  // Position and size in the layout
  QColor color = Qt::white;
  int brightness = 255;
};

/**
 * @brief Widget for visualizing and controlling per-key keyboard backlight
 */
class KeyboardVisualizerWidget : public QWidget
{
  Q_OBJECT

public:
  explicit KeyboardVisualizerWidget( int zones, int maxBrightness = 255, QWidget *parent = nullptr,
                                     bool calibratedLayout = false, const QJsonArray &ledIds = {} );
  ~KeyboardVisualizerWidget() override;

  /**
   * @brief Load current keyboard backlight states from daemon
   */
  void loadCurrentStates( const std::string &statesJSON );

  /**
   * @brief Update the colors of keys from JSON state array
   */
  void updateFromJSON( const QJsonArray &states );

  /**
   * @brief Get current keyboard state as JSON array
   */
  QJsonArray getJSONState() const;

  /**
   * @brief Set global brightness for all keys
   */
  void setGlobalBrightness( int brightness );

  /**
   * @brief Set global color for all keys
   */
  void setGlobalColor( const QColor &color );

  /**
   * @brief Record a zone-to-key mapping
   */
  void recordZoneMapping( int zoneId, const QString &keyName );

  /**
   * @brief Get the key label for a zone ID
   */
  QString getKeyLabel( int zoneId ) const;
signals:
  /**
   * @brief Emitted when a key is selected
   */
  void keySelected( int zoneId );

  /**
   * @brief Emitted when key colors change
   */
  void colorsChanged();

private slots:
  void onKeyClicked();
  void onColorChanged( const QColor &color );

protected:
  void hideEvent( QHideEvent *event ) override;
  void focusOutEvent( QFocusEvent *event ) override;
  void changeEvent( QEvent *event ) override;

private:
  bool eventFilter( QObject *object, QEvent *event ) override;
  void releaseShiftGrab();
  void selectButton( QPushButton *button, bool toggle );
  void showSelectionColorDialog();
  void setupKeyboardLayout();
  void loadZoneMappings( const QString &layout );
  void createKeyButton( int zoneId, const QString &label, int row, int col, int width = 1, int height = 1 );
  QColor applyBrightness( const QColor &color, int brightness ) const;
  void updateKeyAppearance( QPushButton *button, const QColor &color, int brightness );

  int m_zones;
  int m_maxBrightness = 255;
  bool m_calibratedLayout = false;
  bool m_shiftSelecting = false;
  QPointer<QPushButton> m_mouseGrabButton;
  QJsonArray m_ledIds;
  std::vector< KeyboardKey > m_keys;
  QGridLayout *m_layout = nullptr;
  QScrollArea *m_scrollArea = nullptr;
  QWidget *m_keyboardWidget = nullptr;

  // Selected key tracking
  QSet<int> m_selectedZoneIds;
  QSet<QPushButton*> m_selectedButtons;
  QVector<QPushButton*> m_keyButtons;
  QHash<int, QPushButton*> m_zoneToButton;

  // Color picker dialog
  QColorDialog *m_colorDialog = nullptr;

  // Zone mappings
  QMap<int, QString> m_zoneMappings;

  // Background keyboard layout detection thread
  QPointer<QThread> m_layoutThread;
};

} // namespace ucc
