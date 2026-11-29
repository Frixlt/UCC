// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include <QCheckBox>
#include <QPainter>
#include "FluentTheme.hpp"
namespace ucc {
class FluentToggle : public QCheckBox {
public:
  explicit FluentToggle(const QString &text,QWidget *parent=nullptr):QCheckBox(text,parent) {setMinimumHeight(38);}
  QSize sizeHint() const override {
    return QSize(qMax(120, fontMetrics().horizontalAdvance(text()) + 64), qMax(38, fontMetrics().height() + 12));
  }
  QSize minimumSizeHint() const override {
    return QSize(64, qMax(38, fontMetrics().height() + 12));
  }
protected:
  bool hitButton(const QPoint &point) const override {return rect().contains(point);}
  void paintEvent(QPaintEvent *) override {
    QPainter p(this);p.setRenderHint(QPainter::Antialiasing);
    const auto &c=FluentTheme::colors();
    const bool en=isEnabled(), chk=isChecked();
    p.setPen(palette().color(en?QPalette::Active:QPalette::Disabled,QPalette::Text));
    const int textWidth=qMax(0,width()-64);
    const QString label=fontMetrics().elidedText(text(),Qt::ElideRight,textWidth);
    p.drawText(QRect(0,0,textWidth,height()),Qt::AlignVCenter|Qt::AlignLeft,label);
    const QRectF track(width()-46,(height()-22)/2.,42,22);
    const QColor disabledCheckedTrack=FluentTheme::isDark() ? c.disabledText : c.disabledText.darker(125);
    const QColor trackColor=en ? (chk ? c.accent : c.inset) : (chk ? disabledCheckedTrack : c.disabled);
    const QColor thumbColor=en ? (chk ? c.onAccent : c.text) : (chk ? c.onAccent : c.disabledText);
    if (chk) {
      p.setPen(Qt::NoPen);
    } else {
      p.setPen(QPen(en ? c.secondary : c.border, 1.25));
    }
    p.setBrush(trackColor);p.drawRoundedRect(track.adjusted(0.75,0.75,-0.75,-0.75),10.25,10.25);
    p.setPen(Qt::NoPen);
    p.setBrush(thumbColor);p.drawEllipse(QPointF(track.left()+(chk?31:11),track.center().y()),6.5,6.5);
    if(hasFocus()){p.setBrush(Qt::NoBrush);p.setPen(QPen(c.accent,1,Qt::DotLine));p.drawRoundedRect(rect().adjusted(1,1,-1,-1),4,4);}
  }
};
}
