// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include <QBrush>
#include <QFrame>
#include <array>
#include <cstdint>
#if defined(UCC_HAS_X11_BLUR) && QT_CONFIG(xcb)
struct xcb_connection_t;
#endif
namespace ucc {
// Foreground widgets stay sharp; only the desktop behind the panel is blurred.
class FluentSidebar : public QFrame {
public:
  explicit FluentSidebar(QWidget *parent=nullptr);
protected:
  void paintEvent(QPaintEvent *event) override;
  void showEvent(QShowEvent *event) override;
  void resizeEvent(QResizeEvent *event) override;
  void moveEvent(QMoveEvent *event) override;
  bool event(QEvent *event) override;
private:
  void scheduleBackdropBlur();
  void requestBackdropBlur();
  QBrush m_grainBrush;
  bool m_blurPending = false;
#if defined(UCC_HAS_X11_BLUR) && QT_CONFIG(xcb)
  std::array<uint32_t, 4> m_lastBlurRegion{};
  WId m_lastBlurWinId = 0;
  xcb_connection_t *m_lastBlurConnection = nullptr;
  bool m_hasBlurRegion = false;
#endif
};
}
