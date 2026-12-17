// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include <QWidget>
#include <QJsonObject>
#include <QJsonArray>
#include <QJsonDocument>
#include <QHash>
#include <QTableWidget>
#include <QCheckBox>
#include <QComboBox>
#include <QLabel>
#include <QLineEdit>
#include <QPushButton>
#include <QVector>
#include <array>
#include "AsyncOpSlot.hpp"
#include "UccdClient.hpp"

namespace ucc {
class PowerDevicesTab : public QWidget {
  Q_OBJECT
public:
  explicit PowerDevicesTab(UccdClient *client,QWidget *parent=nullptr);
  void reload();
  QJsonObject collect() const;
signals:
  void message(const QString &text);
private:
  struct DeviceRowMeta {
    QString searchKey;
    bool advancedPcie = false;
  };
  void setControlsEnabled(bool enabled);
  void reloadAsync();
  void applySettingsDocument(const QJsonDocument &document);
  void save();
  void scan();
  void showStatus(const QString &json);
  void applyStatusObject(const QJsonObject &status);
  void filter();
  UccdClient *m_client;
  QJsonObject m_settings;
  QJsonArray m_entries;
  QVector<DeviceRowMeta> m_rowMeta;
  QHash<QString,int> m_rowByPath;
  std::array<std::array<QComboBox *,3>,3> m_cpuCombos{};
  QTableWidget *m_devices = nullptr;
  QCheckBox *m_enabled = nullptr,*m_nvidia = nullptr,*m_wakeOnlyLidKbd = nullptr,*m_showAdvancedPcie = nullptr;
  QLabel *m_status = nullptr;
  QLineEdit *m_search = nullptr;
  QPushButton *m_save = nullptr,*m_scan = nullptr;
  AsyncOpSlot m_op;
  AsyncOpSlot m_statusOp;
  QJsonObject m_lastStatusObject;
  bool m_hasLastStatus = false;
  bool m_available = false;
};
}
