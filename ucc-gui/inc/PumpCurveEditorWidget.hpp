// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include <QWidget>
#include <QPainter>
#include <QVector>
#include <QPointF>
#include <QSet>
#include <QPixmap>

/**
 * @brief Pump curve editor widget
 *
 * Provides a visual editor for pump voltage thresholds.
 * The pump has 4 discrete levels (Off, V7, V8, V11) corresponding to
 * integer values 0-3, with 3 temperature threshold points that can be
 * positioned freely between 20 degC and 100 degC. Below the first threshold the
 * pump is Off (level 0); each threshold raises the level by one.
 * 12V (level 4) is intentionally omitted - it can be harmful to the pump.
 *
 * This edits the "tablePump" field in FanProfile.
 */
class PumpCurveEditorWidget : public QWidget {
    Q_OBJECT
public:
    explicit PumpCurveEditorWidget(QWidget *parent = nullptr);
    QSize minimumSizeHint() const override { return QSize(400, 200); }
    QSize sizeHint() const override { return QSize(600, 250); }

    struct Point {
        double temp;   // temperature threshold in degC (20..100)
        int level;     // pump level 0=Off, 1=V7, 2=V8, 3=V11
    };

    const QVector<Point>& points() const { return m_points; }
    void setPoints(const QVector<Point>& pts);
    void setEditable(bool editable);
    bool isEditable() const { return m_editable; }

    /** Set a title string drawn at the top of the widget. */
    void setTitle(const QString &title) { if (m_title != title) { m_title = title; m_gridCacheDirty = true; update(); } }
    QString title() const { return m_title; }

    /** Set the live crosshair position (temperature in degC, pump level 0-3). */
    void setCrosshair( double temp, int level );
    /** Remove the crosshair from the display. */
    void clearCrosshair();
    bool crosshairVisible() const { return m_crosshairVisible; }

    /// Pump level labels
    static QString levelLabel(int level);

signals:
    void pointsChanged(const QVector<Point>&);

protected:
    void paintEvent(QPaintEvent *event) override;
    void resizeEvent(QResizeEvent *event) override;
    void changeEvent(QEvent *event) override;
    void mousePressEvent(QMouseEvent *event) override;
    void mouseMoveEvent(QMouseEvent *event) override;
    void mouseReleaseEvent(QMouseEvent *event) override;

private:
    QVector<Point> m_points;   // exactly 3 threshold points
    int m_draggedIndex = -1;
    bool m_editable = true;
    QString m_title;

    // Live crosshair state
    bool m_crosshairVisible = false;
    double m_crosshairTemp = 0.0;
    int m_crosshairLevel = 0;

    // Multi-select
    QSet<int> m_selectedIndices;
    bool m_ctrlHeld = false;
    bool m_rubberBandActive = false;
    QPoint m_rubberBandOrigin;
    QRect m_rubberBandRect;
    QVector<double> m_dragStartTemps;
    QList<int> m_dragSortedSelected;
    double m_dragStartX = 0.0;
    QSet<int> m_selectionBeforeBand;

    QRectF pointRect(const Point &pt) const;
    void resetInteraction();
    void dragTo(const QPointF& position);
    QPointF toWidget(const Point &pt) const;
    void sortPoints();
    void enforceOrdering(int modifiedIndex = -1);
    void ensureGridCache(const QRectF &plotRect,
                         const QColor &bgColor, const QColor &gridColor, const QColor &labelColor);

    QPixmap m_gridCache;
    QSize m_gridCacheSize;
    qreal m_gridCacheDpr = 0.0;
    QString m_gridCacheTitle;
    QRgb m_gridCacheBg = 0;
    QRgb m_gridCacheGrid = 0;
    QRgb m_gridCacheLabel = 0;
    bool m_gridCacheDirty = true;
};
