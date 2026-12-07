// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include <QWidget>
#include <QColor>
#include <QCheckBox>
#include <QComboBox>
#include <QSpinBox>
#include <QPushButton>
#include <QLabel>
#include <QJsonObject>
#include <array>
#include "AsyncOpSlot.hpp"
#include "UccdClient.hpp"
namespace ucc {
class LightbarTab:public QWidget {
  Q_OBJECT
public:
  explicit LightbarTab(UccdClient *client,QWidget *parent=nullptr);
signals:
  void message(const QString &text);
protected:
  void showEvent(QShowEvent *event) override;
private:
  void resetAsyncOps();
  void setControlsEnabled(bool enabled);
  void setStatusText(const QString &text);
  void applyStatusObject(const QJsonObject &status);
  void reload(bool preserveDirty = false);
  QJsonObject collect() const;
  void save();
  void showStatus();
  struct Mode {QCheckBox *enabled;QComboBox *animation,*color;QSpinBox *brightness;QPushButton *custom;QColor rgb=Qt::white;};
  UccdClient *m_client;
  QJsonObject m_settings;
  QCheckBox *m_managed,*m_silent,*m_welcome;
  QPushButton *m_save,*m_test;
  QLabel *m_status;
  std::array<Mode,3> m_modes;
  AsyncOpSlot m_op;
  AsyncOpSlot m_testOp;
  AsyncOpSlot m_statusOp;
  bool m_available = false;
  bool m_updatingUi = false;
  bool m_dirty = false;
  bool m_statusRefreshPending = false;
};

class LogoTab:public QWidget {
  Q_OBJECT
public:
  explicit LogoTab(UccdClient *client,QWidget *parent=nullptr);
signals:
  void message(const QString &text);
private:
  void setControlsEnabled(bool enabled);
  void setStatusText(const QString &text);
  void applyStatusObject(const QJsonObject &status);
  void reload(bool preserveDirty = false);
  void save();
  UccdClient *m_client;
  QCheckBox *m_enabled = nullptr;
  QSpinBox *m_brightness = nullptr;
  QPushButton *m_colorButton = nullptr;
  QPushButton *m_save = nullptr;
  QLabel *m_status = nullptr;
  QJsonObject m_logoSettings;
  QColor m_rgb = Qt::white;
  AsyncOpSlot m_op;
  bool m_hasLidLogo = false;
  bool m_updatingUi = false;
  bool m_dirty = false;
};
}
