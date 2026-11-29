#include "FluentSidebar.hpp"
#include "FluentTheme.hpp"
#include <QGuiApplication>
#include <QBrush>
#include <QImage>
#include <QPainter>
#include <QLinearGradient>
#include <QTimer>
#include <QShowEvent>
#include <QResizeEvent>
#if defined(UCC_HAS_X11_BLUR) && QT_CONFIG(xcb)
#include <QtGui/qguiapplication_platform.h>
#include <xcb/xcb.h>
#include <cstdlib>
#endif
namespace ucc {
FluentSidebar::FluentSidebar(QWidget *parent) : QFrame(parent) {
  setObjectName("sidebar");
  static const QImage grain=[] {
    QImage tile(64,64,QImage::Format_ARGB32_Premultiplied);tile.fill(Qt::transparent);
    for(int y=0;y<64;++y) for(int x=0;x<64;++x) {
      const int n=(x*17+y*23+x*y*7)%13;
      const int color=n<6 ? 0 : 255;
      tile.setPixelColor(x,y,QColor(color,color,color,n%4));
    }
    return tile;
  }();
  m_grainBrush = QBrush(grain);
}
void FluentSidebar::paintEvent(QPaintEvent *event) {
  {
    QPainter p(this);
    // Offscreen reference renders have no desktop behind the window.
    if (QGuiApplication::platformName()=="offscreen") p.fillRect(rect(),FluentTheme::colors().canvas);
    QLinearGradient tint(rect().topLeft(),rect().bottomRight());
    tint.setColorAt(0,FluentTheme::isDark() ? QColor(32,38,49,238) : QColor(240,244,251,238));
    tint.setColorAt(1,FluentTheme::isDark() ? QColor(27,33,44,238) : QColor(227,235,248,238));
    p.fillRect(rect(),tint);
    p.fillRect(rect(), m_grainBrush);
  }
  QFrame::paintEvent(event);
}
void FluentSidebar::showEvent(QShowEvent *event) {
  QFrame::showEvent(event);
  scheduleBackdropBlur();
}
void FluentSidebar::resizeEvent(QResizeEvent *event) {
  QFrame::resizeEvent(event);
  scheduleBackdropBlur();
}
void FluentSidebar::scheduleBackdropBlur() {
  if (m_blurPending) return;
  m_blurPending = true;
  QTimer::singleShot(0,this,[this]{
    m_blurPending = false;
    requestBackdropBlur();
  });
}
void FluentSidebar::requestBackdropBlur() {
#if defined(UCC_HAS_X11_BLUR) && QT_CONFIG(xcb)
  if (QGuiApplication::platformName()!="xcb" || !window() || !window()->isVisible()) return;
  auto *native=qGuiApp->nativeInterface<QNativeInterface::QX11Application>();
  if (!native) return;
  auto *connection=native->connection();
  if (!connection) return;
  static xcb_connection_t *cachedConnection = nullptr;
  static xcb_atom_t cachedAtom = XCB_ATOM_NONE;
  if (cachedConnection != connection || cachedAtom == XCB_ATOM_NONE) {
    constexpr char property[]="_KDE_NET_WM_BLUR_BEHIND_REGION";
    auto *reply=xcb_intern_atom_reply(connection,xcb_intern_atom(connection,0,sizeof(property)-1,property),nullptr);
    if (!reply) return;
    cachedAtom = reply->atom;
    cachedConnection = connection;
    std::free(reply);
    if (cachedAtom == XCB_ATOM_NONE) return;
  }
  const auto origin=mapTo(window(),QPoint());const qreal scale=window()->devicePixelRatioF();
  const std::array<uint32_t, 4> region={
    static_cast<uint32_t>(qMax(0, qRound(origin.x()*scale))),
    static_cast<uint32_t>(qMax(0, qRound(origin.y()*scale))),
    static_cast<uint32_t>(qMax(0, qRound(width()*scale))),
    static_cast<uint32_t>(qMax(0, qRound(height()*scale)))
  };
  const WId winId = window()->winId();
  if (m_hasBlurRegion && m_lastBlurWinId == winId && m_lastBlurRegion == region) return;
  xcb_change_property(connection,XCB_PROP_MODE_REPLACE,winId,cachedAtom,XCB_ATOM_CARDINAL,32,4,region.data());
  xcb_flush(connection);
  m_lastBlurRegion = region;
  m_lastBlurWinId = winId;
  m_hasBlurRegion = true;
  // Compositors that support this window property blur the backdrop; others
  // retain the same translucent tint and grain without changing WM settings.
#endif
}
}
