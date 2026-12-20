// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include "PreviewMode.hpp"
#include <QFile>
#include <QFileInfo>
#include <QJsonDocument>
#include <QJsonObject>
#include <QSettings>
#ifdef Q_OS_UNIX
#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>
#endif
namespace ucc {
inline bool importDesktopPreferences(const QString &path, QString &error) {
  if (readOnlyPreview) {
    error = "Preference import is disabled in read-only preview";
    return false;
  }
  QFile file;
#ifdef Q_OS_UNIX
  const QByteArray encodedPath = QFile::encodeName(path);
  const int fd = ::open(
      encodedPath.constData(),
      O_RDONLY | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW | O_NOCTTY);
  if (fd < 0) {
    error = "Cannot read desktop preferences";
    return false;
  }
  struct stat st {};
  if (::fstat(fd, &st) != 0 || !S_ISREG(st.st_mode)) {
    ::close(fd);
    error = "Cannot read desktop preferences";
    return false;
  }
  if (!file.open(fd, QIODevice::ReadOnly, QFileDevice::AutoCloseHandle) ||
      file.isSequential()) {
    if (!file.isOpen()) {
      ::close(fd);
    }
    error = "Cannot read desktop preferences";
    return false;
  }
#else
  const QFileInfo info(path);
  if (info.isSymLink() || !info.isFile()) {
    error = "Cannot read desktop preferences";
    return false;
  }
  file.setFileName(path);
  if (!file.open(QIODevice::ReadOnly) || file.isSequential()) {
    error = "Cannot read desktop preferences";
    return false;
  }
#endif
  const QByteArray raw = file.read(16385);
  if (raw.size() > 16384) {
    error = "Cannot read desktop preferences";
    return false;
  }
  const auto doc = QJsonDocument::fromJson(raw);
  const auto settings = doc.object();
  const auto theme = settings["theme"].toString();
  if (!doc.isObject() || !settings["startMinimized"].isBool() ||
      (theme != "light" && theme != "dark" && theme != "auto")) {
    error = "Invalid desktop preferences";
    return false;
  }
  QSettings desktop("UniwillControlCenter", "desktop"),
      appearance("UniwillControlCenter", "appearance");
  const bool hadDesktop = desktop.contains("startMinimized");
  const QVariant prevDesktop = desktop.value("startMinimized");
  desktop.setValue("startMinimized", settings["startMinimized"].toBool());
  desktop.sync();
  if (desktop.status() != QSettings::NoError) {
    error = "Could not save desktop preferences";
    return false;
  }
  appearance.setValue("themeMode",
                      theme == "light" ? 0 : theme == "dark" ? 1 : 2);
  appearance.sync();
  if (appearance.status() != QSettings::NoError) {
    if (hadDesktop) {
      desktop.setValue("startMinimized", prevDesktop);
    } else {
      desktop.remove("startMinimized");
    }
    desktop.sync();
    error = "Could not save desktop preferences";
    return false;
  }
  return true;
}
inline bool startMinimizedPreference() {
  return !readOnlyPreview && QSettings("UniwillControlCenter", "desktop")
                                 .value("startMinimized", false)
                                 .toBool();
}
} // namespace ucc
