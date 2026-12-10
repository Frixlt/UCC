// SPDX-License-Identifier: GPL-3.0-or-later
#include "PumpCurveEditorWidget.hpp"
#include <QPainter>
#include <QPolygonF>
#include <QPalette>
#include <QMouseEvent>
#include <QResizeEvent>
#include <QEvent>
#include <algorithm>
#include <cmath>
#include <ranges>

PumpCurveEditorWidget::PumpCurveEditorWidget(QWidget *parent)
    : QWidget(parent)
{
    // Default 3 threshold points: each one bumps pump level up by 1
    // Levels: Off -> V7 -> V8 -> V11
    // 12V intentionally omitted - it can be harmful to the pump
    m_points = {
        {40.0, 1},  // at 40 degC: pump goes to level 1 (V7)
        {55.0, 2},  // at 55 degC: pump goes to level 2 (V8)
        {70.0, 3},  // at 70 degC: pump goes to level 3 (V11)
    };
    setMinimumSize(160, 140);
    setSizePolicy(QSizePolicy::Expanding, QSizePolicy::Expanding);
}

QString PumpCurveEditorWidget::levelLabel(int level) {
    switch (level) {
        case 0: return QStringLiteral("Off");
        case 1: return QStringLiteral("7V");
        case 2: return QStringLiteral("8V");
        case 3: return QStringLiteral("11V");
        case 4: return QStringLiteral("12V");
        default: return QStringLiteral("?");
    }
}

void PumpCurveEditorWidget::setPoints(const QVector<Point>& pts) {
    resetInteraction();

    m_points.clear();
    m_points.reserve(pts.size());
    for (const Point& pt : pts) {
        if (!std::isfinite(pt.temp))
            continue;
        m_points.append({
            std::clamp(pt.temp, 20.0, 100.0),
            std::clamp(pt.level, 1, 3)
        });
    }
    // Sort before truncating so legacy 4-point profiles drop the highest threshold (12V)
    sortPoints();
    if (m_points.size() > 3)
        m_points.resize(3);
    while (m_points.size() < 3) {
        int lvl = static_cast<int>(m_points.size()) + 1;
        m_points.append({20.0 + lvl * 20.0, lvl});
    }
    sortPoints();
    enforceOrdering();
    m_selectedIndices.clear();
    update();
    emit pointsChanged(m_points);
}

void PumpCurveEditorWidget::resetInteraction() {
    m_draggedIndex = -1;
    m_dragStartTemps.clear();
    m_dragSortedSelected.clear();
    m_rubberBandActive = false;
    m_rubberBandRect = QRect();
    m_selectionBeforeBand.clear();
}

void PumpCurveEditorWidget::setEditable(bool editable) {
    if (m_editable == editable) return;
    resetInteraction();
    m_editable = editable;
    update();
}

void PumpCurveEditorWidget::sortPoints() {
    std::ranges::sort(m_points, {}, &Point::temp);
    // Re-assign levels 1..3 in temperature order
    for (int i = 0; i < m_points.size(); ++i)
        m_points[i].level = i + 1;
}

void PumpCurveEditorWidget::setCrosshair( double temp, int level )
{
    if (!std::isfinite(temp))
        return;
    const int clampedLevel = std::clamp( level, 0, 3 );
    if (m_crosshairVisible && qFuzzyCompare(m_crosshairTemp, temp) && m_crosshairLevel == clampedLevel)
        return;
    m_crosshairVisible = true;
    m_crosshairTemp = temp;
    m_crosshairLevel = clampedLevel;
    update();
}

void PumpCurveEditorWidget::clearCrosshair()
{
    if (!m_crosshairVisible)
        return;
    m_crosshairVisible = false;
    update();
}

QPointF PumpCurveEditorWidget::toWidget(const Point& pt) const {
    const int left = 80, right = 20, top = 28, bottom = 68;
    const double plotW = std::max(1.0, static_cast<double>(width() - left - right));
    const double plotH = std::max(1.0, static_cast<double>(height() - top - bottom));
    const double safeTemp = std::isfinite(pt.temp) ? pt.temp : 20.0;
    const int safeLevel = std::clamp(pt.level, 0, 3);
    double x = left + (safeTemp - 20.0) / 80.0 * plotW;
    // Map level 0..3 to y axis (bottom=0, top=3)
    double y = top + (1.0 - safeLevel / 3.0) * plotH;
    return QPointF(x, y);
}

QRectF PumpCurveEditorWidget::pointRect(const Point& pt) const {
    QPointF c = toWidget(pt);
    return QRectF(c.x() - 8.0, c.y() - 8.0, 16.0, 16.0);
}

void PumpCurveEditorWidget::enforceOrdering(int modifiedIndex) {
    // Ensure temperatures are in ascending order with minimum 1 degC gap
    if (modifiedIndex >= 0 && modifiedIndex < m_points.size()) {
        m_points[modifiedIndex].temp = std::clamp(m_points[modifiedIndex].temp, 20.0, 100.0);
        for (int i = modifiedIndex - 1; i >= 0; --i) {
            if (m_points[i].temp >= m_points[i + 1].temp) {
                m_points[i].temp = std::max(m_points[i + 1].temp - 1.0, 20.0);
            }
        }
        for (int i = modifiedIndex + 1; i < m_points.size(); ++i) {
            if (m_points[i].temp <= m_points[i - 1].temp) {
                m_points[i].temp = std::min(m_points[i - 1].temp + 1.0, 100.0);
            }
        }
    }
    for (int i = 1; i < m_points.size(); ++i) {
        if (m_points[i].temp <= m_points[i - 1].temp) {
            m_points[i].temp = std::min(m_points[i - 1].temp + 1.0, 100.0);
        }
    }
    // Backward pass to fix overflows
    for (int i = m_points.size() - 2; i >= 0; --i) {
        if (m_points[i].temp >= m_points[i + 1].temp) {
            m_points[i].temp = std::max(m_points[i + 1].temp - 1.0, 20.0);
        }
    }
}

void PumpCurveEditorWidget::resizeEvent(QResizeEvent *event) {
    m_gridCacheDirty = true;
    QWidget::resizeEvent(event);
}

void PumpCurveEditorWidget::changeEvent(QEvent *event) {
    if (event) {
        switch (event->type()) {
        case QEvent::PaletteChange:
        case QEvent::StyleChange:
        case QEvent::FontChange:
#if QT_VERSION >= QT_VERSION_CHECK(6, 6, 0)
        case QEvent::DevicePixelRatioChange:
#endif
            m_gridCacheDirty = true;
            break;
        default:
            break;
        }
    }
    QWidget::changeEvent(event);
}

void PumpCurveEditorWidget::ensureGridCache(const QRectF &plotRect,
                                            const QColor &bgColor, const QColor &gridColor,
                                            const QColor &labelColor) {
    const qreal dpr = devicePixelRatioF();
    const QSize logicalSize = size();
    if (logicalSize.isEmpty())
        return;

    const bool unchanged = !m_gridCacheDirty
        && !m_gridCache.isNull()
        && m_gridCacheSize == logicalSize
        && qFuzzyCompare(m_gridCacheDpr, dpr)
        && m_gridCacheTitle == m_title
        && m_gridCacheBg == bgColor.rgba()
        && m_gridCacheGrid == gridColor.rgba()
        && m_gridCacheLabel == labelColor.rgba();
    if (unchanged)
        return;

    const int left = 80, right = 20, top = 28;
    const QSize pixelSize(qMax(1, qRound(logicalSize.width() * dpr)),
                          qMax(1, qRound(logicalSize.height() * dpr)));
    if (m_gridCache.size() != pixelSize)
        m_gridCache = QPixmap(pixelSize);
    m_gridCache.setDevicePixelRatio(dpr);
    m_gridCache.fill(bgColor);

    QPainter gp(&m_gridCache);
    gp.setRenderHint(QPainter::Antialiasing);

    // Draw title at the top of the widget if set
    if (!m_title.isEmpty()) {
        QFont titleFont = font();
        titleFont.setPointSize(11);
        titleFont.setWeight(QFont::Bold);
        gp.setFont(titleFont);
        gp.setPen(labelColor);
        QRectF titleRect(left, 2, logicalSize.width() - left - right, top - 4);
        gp.drawText(titleRect, Qt::AlignLeft | Qt::AlignVCenter, m_title);
    }

    QFont tickFont = font();
    tickFont.setPointSize(9);
    tickFont.setWeight(QFont::Normal);
    gp.setFont(tickFont);

    // Y grid/ticks/labels: pump levels Off, 7V, 8V, 11V
    for (int lvl = 0; lvl <= 3; ++lvl) {
        double frac = lvl / 3.0;
        qreal y = plotRect.top() + (1.0 - frac) * plotRect.height();
        qreal yy = qRound(y) + 0.5;
        gp.setPen(gridColor);
        gp.drawLine(QPointF(qRound(plotRect.left()) + 0.5, yy),
                    QPointF(qRound(plotRect.right()) + 0.5, yy));
        gp.setPen(labelColor);
        QRectF labelRect(0, yy - 12, left - 16, 24);
        gp.drawText(labelRect, Qt::AlignRight | Qt::AlignVCenter, levelLabel(lvl));
    }

    // X grid/ticks/labels: 20-100 degC
    const int tickStep = (logicalSize.width() - left - right) < 850 ? 10 : 5;
    for (int temp = 20; temp <= 100; temp += tickStep) {
        double frac = (temp - 20.0) / 80.0;
        qreal x = plotRect.left() + frac * plotRect.width();
        qreal xx = qRound(x) + 0.5;
        gp.setPen(gridColor);
        gp.drawLine(QPointF(xx, qRound(plotRect.top()) + 0.5),
                    QPointF(xx, qRound(plotRect.bottom()) + 0.5));
        gp.setPen(labelColor);
        QRectF labelRect(xx - 20, plotRect.bottom() + 12, 40, 20);
        gp.drawText(labelRect, Qt::AlignHCenter | Qt::AlignTop,
                    QString::number(temp) + QChar(0x00B0) + "C");
    }

    // Y axis label
    QFont yFont = font();
    yFont.setPointSize(10);
    gp.setPen(labelColor);
    gp.save();
    int yLabelX = 14; // close to the left edge of the widget
    gp.translate(yLabelX, plotRect.center().y());
    gp.rotate(-90);
    gp.setFont(yFont);
    QRectF yLabelRect(-plotRect.height() / 2, -12, plotRect.height(), 24);
    gp.drawText(yLabelRect, Qt::AlignCenter, "Pump Level");
    gp.restore();

    // X axis label
    QFont axisFont = font();
    axisFont.setPointSize(11);
    gp.setFont(axisFont);
    gp.setPen(labelColor);
    QRectF xLabelRect(plotRect.left(), plotRect.bottom() + 28, plotRect.width(), 20);
    gp.drawText(xLabelRect, Qt::AlignHCenter | Qt::AlignTop, QString::fromUtf8("Temperature (°C)"));

    // Border
    gp.setPen(QPen(labelColor, 1));
    QRectF borderRect(qRound(plotRect.left()) + 0.5, qRound(plotRect.top()) + 0.5,
                      qRound(plotRect.width()) - 1.0, qRound(plotRect.height()) - 1.0);
    gp.drawRect(borderRect);

    m_gridCacheSize = logicalSize;
    m_gridCacheDpr = dpr;
    m_gridCacheTitle = m_title;
    m_gridCacheBg = bgColor.rgba();
    m_gridCacheGrid = gridColor.rgba();
    m_gridCacheLabel = labelColor.rgba();
    m_gridCacheDirty = false;
}

void PumpCurveEditorWidget::paintEvent(QPaintEvent*) {
    QPainter p(this);
    p.setRenderHint(QPainter::Antialiasing);

    const QPalette &pal = palette();
    const QColor bgColor       = pal.color(QPalette::Base);
    const QColor gridColor     = pal.color(QPalette::Mid);
    const QColor labelColor    = pal.color(QPalette::Text);
    const QColor brightText    = pal.color(QPalette::BrightText);
    const QColor disabledFill  = pal.color(QPalette::Disabled, QPalette::Mid);
    const QColor disabledBorder= pal.color(QPalette::Disabled, QPalette::Light);

    // Data-visualization colors: warm tones that won't collide with
    // typical blue-ish GUI highlight/link palette roles.
    const bool darkTheme = bgColor.lightnessF() < 0.5;
    const QColor curveColor    = darkTheme ? QColor( 0x3f, 0xa9, 0xf5 ) : QColor( 0x19, 0x76, 0xd2 );
    const QColor accentColor   = darkTheme ? QColor( 0xff, 0x57, 0x22 ) : QColor( 0xe6, 0x4a, 0x19 );
    const QColor selectedFill  = darkTheme ? QColor( 0xff, 0xa7, 0x26 ) : QColor( 0xfb, 0x8c, 0x00 );
    const QColor selectedBorder= darkTheme ? QColor( 0xff, 0x6f, 0x00 ) : QColor( 0xe6, 0x51, 0x00 );

    const int left = 80, right = 20, top = 28, bottom = 68;
    QRectF plotRect(left, top,
                    std::max(1.0, static_cast<double>(width() - left - right)),
                    std::max(1.0, static_cast<double>(height() - top - bottom)));

    // Blit cached static background/grid/axes/labels layer; only dynamic curve,
    // points, crosshair, and rubber band are painted per frame.
    ensureGridCache(plotRect, bgColor, gridColor, labelColor);
    if (!m_gridCache.isNull())
        p.drawPixmap(0, 0, m_gridCache);
    else
        p.fillRect(rect(), bgColor);

    QFont tickFont = font();
    tickFont.setPointSize(9);
    tickFont.setWeight(QFont::Normal);

    // Draw step curve: Off from left edge to first point, then steps
    if (!m_points.isEmpty()) {
        QPolygonF projected;
        projected.reserve(m_points.size());
        for (const Point &pt : m_points)
            projected.append(toWidget(pt));

        p.setPen(QPen(curveColor, 3));
        p.setFont(tickFont);

        // Baseline: Off level from left edge to first threshold, then step-wise to right edge
        const double offY = plotRect.top() + plotRect.height();  // level 0 = bottom
        QPolygonF stepPoly;
        stepPoly.reserve(projected.size() * 2 + 2);
        stepPoly.append(QPointF(plotRect.left(), offY));
        stepPoly.append(QPointF(projected.first().x(), offY));
        stepPoly.append(projected.first());
        for (qsizetype i = 0; i < projected.size() - 1; ++i) {
            const QPointF &cur = projected[i];
            const QPointF &next = projected[i + 1];
            stepPoly.append(QPointF(next.x(), cur.y()));
            stepPoly.append(next);
        }
        stepPoly.append(QPointF(plotRect.right(), projected.last().y()));
        p.drawPolyline(stepPoly);

        // Draw points
        const int pointCount = static_cast<int>(projected.size());
        for (int i = 0; i < pointCount; ++i) {
            const QPointF &wp = projected[i];
            const QRectF r(wp.x() - 8.0, wp.y() - 8.0, 16.0, 16.0);
            if (m_editable) {
                bool selected = m_selectedIndices.contains(i);
                if (selected) {
                    p.setBrush(selectedFill);
                    p.setPen(QPen(selectedBorder, 2));
                } else {
                    p.setBrush(brightText);
                    p.setPen(QPen(curveColor, 2));
                }
            } else {
                p.setBrush(disabledFill);
                p.setPen(QPen(disabledBorder, 2));
            }
            p.drawEllipse(r);

            // Draw temperature label next to the point without spilling into the Y axis margin
            p.setPen(labelColor);
            QString tempLabel = QString::number(qRound(m_points[i].temp)) + QChar(0x00B0);
            const bool placeRight = (wp.x() - plotRect.left()) < 48.0;
            QRectF tLabelRect = placeRight
                ? QRectF(wp.x() + 10, wp.y() + 6, 42, 16)
                : QRectF(wp.x() - 50, wp.y() + 6, 42, 16);
            p.drawText(tLabelRect, (placeRight ? Qt::AlignLeft : Qt::AlignRight) | Qt::AlignVCenter, tempLabel);
        }
    }

    // Draw live crosshair overlay
    if (m_crosshairVisible) {
        Point crossPt { m_crosshairTemp, m_crosshairLevel };
        QPointF cp = toWidget(crossPt);

        // Clamp to plot area
        cp.setX(std::clamp(cp.x(), (double)plotRect.left(), (double)plotRect.right()));
        cp.setY(std::clamp(cp.y(), (double)plotRect.top(), (double)plotRect.bottom()));

        // Dashed crosshair lines
        QPen crossPen(accentColor, 1.5, Qt::DashLine);
        p.setPen(crossPen);
        p.drawLine(QPointF(cp.x(), plotRect.top()), QPointF(cp.x(), plotRect.bottom()));
        p.drawLine(QPointF(plotRect.left(), cp.y()), QPointF(plotRect.right(), cp.y()));

        // Crosshair dot
        p.setBrush(accentColor);
        p.setPen(QPen(brightText, 1.5));
        p.drawEllipse(cp, 5.0, 5.0);

        // Labels
        QFont labelFont = font();
        labelFont.setPointSize(8);
        labelFont.setWeight(QFont::Bold);
        p.setFont(labelFont);

        // Temperature label (below X axis)
        QString tempLabel = QString::number(m_crosshairTemp, 'f', 0) + QChar(0x00B0) + "C";
        p.setPen(accentColor);
        QRectF tempLabelRect(cp.x() - 20, plotRect.bottom() + 1, 40, 14);
        p.fillRect(tempLabelRect, bgColor);
        p.drawText(tempLabelRect, Qt::AlignHCenter | Qt::AlignTop, tempLabel);

        // Level label (left of Y axis) — clear the tick-label region without erasing the Y axis title
        QString lvlLabel = levelLabel(m_crosshairLevel);
        QRectF lvlLabelRect(plotRect.left() - 55, cp.y() - 7, 53, 14);
        p.fillRect(QRectF(26, cp.y() - 12, left - 28, 24), bgColor);
        p.drawText(lvlLabelRect, Qt::AlignRight | Qt::AlignVCenter, lvlLabel);
    }

    // Draw rubber band
    if (m_rubberBandActive && m_rubberBandRect.isValid()) {
        QColor bandFill = selectedFill;
        bandFill.setAlpha(40);
        QColor bandBorder = selectedFill;
        bandBorder.setAlpha(160);
        p.setBrush(bandFill);
        p.setPen(QPen(bandBorder, 1, Qt::DashLine));
        p.drawRect(m_rubberBandRect);
    }
}

void PumpCurveEditorWidget::mousePressEvent(QMouseEvent* e) {
    if (!m_editable || e->button() != Qt::LeftButton) return;
    resetInteraction();
    m_ctrlHeld = (e->modifiers() & Qt::ControlModifier);

    int hitIndex = -1;
    for (int i = 0; i < m_points.size(); ++i) {
        if (pointRect(m_points[i]).contains(e->pos())) {
            hitIndex = i;
            break;
        }
    }

    if (hitIndex >= 0) {
        if (m_ctrlHeld) {
            if (m_selectedIndices.contains(hitIndex))
                m_selectedIndices.remove(hitIndex);
            else
                m_selectedIndices.insert(hitIndex);
            update();
            return;
        } else {
            if (!m_selectedIndices.contains(hitIndex)) {
                m_selectedIndices.clear();
                m_selectedIndices.insert(hitIndex);
            }
        }
        m_draggedIndex = hitIndex;
        m_dragStartX = e->pos().x();
        m_dragStartTemps.resize(m_points.size());
        for (int i = 0; i < m_points.size(); ++i)
            m_dragStartTemps[i] = m_points[i].temp;
        m_dragSortedSelected = m_selectedIndices.values();
        std::ranges::sort(m_dragSortedSelected);
        update();
        return;
    }

    // Rubber band
    if (!m_ctrlHeld)
        m_selectedIndices.clear();
    m_selectionBeforeBand = m_selectedIndices;
    m_rubberBandActive = true;
    m_rubberBandOrigin = e->pos();
    m_rubberBandRect = QRect();
    update();
}

void PumpCurveEditorWidget::mouseMoveEvent(QMouseEvent* e) {
    if (!m_editable || !(e->buttons() & Qt::LeftButton)) return;

    if (m_rubberBandActive) {
        m_rubberBandRect = QRect(m_rubberBandOrigin, e->pos()).normalized();
        m_selectedIndices = m_selectionBeforeBand;
        for (int i = 0; i < m_points.size(); ++i) {
            QPointF wp = toWidget(m_points[i]);
            if (m_rubberBandRect.contains(wp.toPoint()))
                m_selectedIndices.insert(i);
        }
        update();
        return;
    }

    if (m_draggedIndex < 0) return;
    dragTo(e->position());
}

void PumpCurveEditorWidget::dragTo(const QPointF& position) {
    if (m_draggedIndex < 0 || m_dragStartTemps.size() != m_points.size()) return;

    // Drag horizontally (temperature only; levels are fixed 1..3)
    const int left = 80, right = 20;
    const double plotW = std::max(1.0, static_cast<double>(width() - left - right));
    if (!std::isfinite(position.x()) || !std::isfinite(m_dragStartX)) return;
    double deltaX = position.x() - m_dragStartX;
    double deltaTemp = deltaX / plotW * 80.0;

    QVector<double> previousTemps;
    previousTemps.reserve(m_points.size());
    for (const Point& pt : m_points)
        previousTemps.append(pt.temp);

    for (int i = 0; i < m_points.size(); ++i)
        m_points[i].temp = m_dragStartTemps[i];

    for (int idx : m_selectedIndices) {
        if (idx < 0 || idx >= m_points.size()) continue;
        double newTemp = m_dragStartTemps[idx] + deltaTemp;
        m_points[idx].temp = static_cast<double>(qRound(std::clamp(newTemp, 20.0, 100.0)));
    }

    // Enforce ordering from every selected point in the drag direction so all
    // selected points take priority over unselected neighbours.
    if (m_dragSortedSelected.isEmpty()) {
        enforceOrdering(m_draggedIndex);
    } else if (deltaTemp < 0.0) {
        for (auto it = m_dragSortedSelected.crbegin(); it != m_dragSortedSelected.crend(); ++it) {
            enforceOrdering(*it);
        }
    } else {
        for (int idx : m_dragSortedSelected) {
            enforceOrdering(idx);
        }
    }

    bool changed = false;
    for (int i = 0; i < m_points.size(); ++i) {
        if (m_points[i].temp != previousTemps[i]) {
            changed = true;
            break;
        }
    }
    if (!changed) return;

    update();
    emit pointsChanged(m_points);
}

void PumpCurveEditorWidget::mouseReleaseEvent(QMouseEvent* e) {
    if (e->button() != Qt::LeftButton) return;
    if (m_draggedIndex >= 0) dragTo(e->position());
    if (m_rubberBandActive) {
        m_rubberBandActive = false;
        m_rubberBandRect = QRect();
        update();
    }
    resetInteraction();
}
