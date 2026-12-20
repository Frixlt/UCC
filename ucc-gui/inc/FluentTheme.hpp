// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include <QApplication>
#include <QObject>
#include <QColor>
#include <QComboBox>
#include <QFrame>
#include <QIcon>
#include <QHBoxLayout>
#include <QLabel>
#include <QStringList>
namespace ucc::FluentTheme {
enum class Mode { Light, Dark, Auto };
struct Colors {
  QColor canvas, surface, inset, text, secondary, border, accent, onAccent,
         hover, selected, disabled, disabledText, success, warning;
};
class ThemeEvents : public QObject {
  Q_OBJECT
public:
  using QObject::QObject;
signals:
  void changed();
};
ThemeEvents *events();
Mode mode();
bool isDark();
const Colors &colors();
void setMode(Mode mode, bool persist = true);
#if QT_VERSION >= QT_VERSION_CHECK(6, 5, 0)
void updateSystemScheme(Qt::ColorScheme scheme);
#endif
QString modeLabel();
QComboBox *createSelector(QWidget *parent = nullptr);
void apply(QApplication &app);
QFrame *createCard(QWidget *parent = nullptr);
void collapseWhenEmpty(QFrame *card);
void styleSliderRow(QHBoxLayout *layout, QLabel *value);
QIcon icon(const QString &name);
QIcon icon(const QString &name, const QColor &stroke);
}

namespace ucc {
inline const QStringList &modeKeys() {
  static const QStringList keys = {QStringLiteral("ac"), QStringLiteral("type_c"), QStringLiteral("bat")};
  return keys;
}
}
