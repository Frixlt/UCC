// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include <QDateTime>
#include <QFrame>
#include <QPointer>
#include <QVector>
class QPushButton;
class QListWidget;
class QLabel;
namespace ucc {
class NotificationCenter : public QFrame {
  Q_OBJECT
public:
  NotificationCenter(QPushButton *bell, QWidget *parent);
  void addEvent(const QString &section, const QString &message,
                const QDateTime &time = QDateTime::currentDateTime());
  int eventCount() const { return m_events.size(); }
  int unreadCount() const;
  void markAllRead();
  void clearAll();
private:
  struct Event { QString section, message; QDateTime time; bool unread=true; };
  QVector<Event> m_events;
  QPointer<QPushButton> m_bell;
  QPushButton *m_read, *m_clear;
  QListWidget *m_list;
  QLabel *m_empty;
  bool m_bellIconValid = false;
  bool m_bellIconHasUnread = false;
  bool m_bellIconDark = false;
  void refresh();
  void updateCardReadState(int row);
  void syncChrome();
  void refreshBell(int unread);
  void refreshBell() { refreshBell(unreadCount()); }
  void openPanel();
  static QWidget *buildCard(const Event &event, QSize &hintOut);
};
}
