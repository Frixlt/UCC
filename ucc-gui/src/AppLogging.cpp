// SPDX-License-Identifier: GPL-3.0-or-later
#include "AppLogging.hpp"
#include "PreviewMode.hpp"
#include "version.h"
#include <QCoreApplication>
#include <QDateTime>
#include <QDir>
#include <QFile>
#include <QLoggingCategory>
#include <QSettings>
#include <QStandardPaths>
#include <QtGlobal>
#include <cerrno>
#include <cstdio>
#include <cstring>
#include <fcntl.h>
#include <mutex>
#include <sys/stat.h>
#include <unistd.h>

namespace ucc::AppLogging {
namespace {
struct State {
  std::recursive_mutex mutex;
  QFile file;
  QString path,error;
  QtMessageHandler previous=nullptr;
  bool enabled=false;
  unsigned sequence=0;
  qint64 writtenBytes=0;
};
State &state() {static State value;return value;}
QString timestamp() {return QDateTime::currentDateTime().toString(Qt::ISODateWithMs);}
int openVerifiedLogsDirFd(const QString &dirPath, QString &error) {
  if(dirPath.isEmpty() || !dirPath.startsWith(QLatin1Char('/'))) {
    error="No private user-owned logs directory is available";
    return -1;
  }
  const QStringList parts = QDir::cleanPath(dirPath).split(QLatin1Char('/'), Qt::SkipEmptyParts);
  if(parts.isEmpty()) {
    error="Invalid logs directory path: "+dirPath;
    return -1;
  }
  int curFd = ::open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
  if(curFd < 0) {
    error=QString::fromLocal8Bit(std::strerror(errno));
    return -1;
  }
  const uid_t euid = ::geteuid();
  for(int i = 0; i < parts.size(); ++i) {
    const QByteArray comp = QFile::encodeName(parts[i]);
    const bool isLeaf = (i + 1 == parts.size());
    int nextFd = ::openat(curFd, comp.constData(), O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    if(nextFd < 0 && errno == ENOENT) {
      if(::mkdirat(curFd, comp.constData(), 0700) < 0 && errno != EEXIST) {
        error="Cannot create the logs directory: "+dirPath+" ("+QString::fromLocal8Bit(std::strerror(errno))+")";
        ::close(curFd);
        return -1;
      }
      nextFd = ::openat(curFd, comp.constData(), O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    }
    ::close(curFd);
    if(nextFd < 0) {
      error="Cannot safely open logs directory component: "+dirPath+" ("+QString::fromLocal8Bit(std::strerror(errno))+")";
      return -1;
    }
    curFd = nextFd;
    if(isLeaf) {
      struct stat st{};
      if(::fstat(curFd, &st) != 0 || !S_ISDIR(st.st_mode) || st.st_uid != euid) {
        error="Logs directory is not a private user-owned directory: "+dirPath;
        ::close(curFd);
        return -1;
      }
      if((st.st_mode & 0777) != 0700 && ::fchmod(curFd, 0700) != 0) {
        error="Cannot set permissions on the logs directory: "+dirPath;
        ::close(curFd);
        return -1;
      }
    }
  }
  return curFd;
}
void pruneFiles(int dirFd, const QString &dirPath, const QString &activeFileName) {
  const auto files=QDir(dirPath).entryInfoList({"ucc-gui-*.log"},QDir::Files|QDir::NoSymLinks,QDir::Time|QDir::Reversed);
  int remaining=files.size();
  for(const auto &file:files) {
    if(remaining<=maxFiles) break;
    const QString name = file.fileName();
    if(name == activeFileName) continue;
    const QByteArray encodedName = QFile::encodeName(name);
    if(::unlinkat(dirFd, encodedName.constData(), 0) == 0) --remaining;
  }
}
bool openFile() {
  auto &s=state();s.file.close();s.writtenBytes=0;s.path.clear();
  const QString dirPath = directory();
  const int dirFd = openVerifiedLogsDirFd(dirPath, s.error);
  if(dirFd < 0) return false;
  const QString fileName = "ucc-gui-"+QDateTime::currentDateTime().toString("yyyyMMdd-HHmmss-zzz")+"-"+QString::number(QCoreApplication::applicationPid())+"-"+QString::number(++s.sequence)+".log";
  const QString candidatePath = dirPath+"/"+fileName;
  const QByteArray encodedName = QFile::encodeName(fileName);
  const int fd = ::openat(dirFd, encodedName.constData(), O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600);
  if(fd < 0) {
    s.path.clear();
    s.error=QString::fromLocal8Bit(std::strerror(errno));
    ::close(dirFd);
    return false;
  }
  s.file.setFileName(candidatePath);
  if(!s.file.open(fd, QIODevice::WriteOnly, QFileDevice::AutoCloseHandle)) {
    s.path.clear();
    s.error=s.file.errorString();
    ::close(fd);
    ::unlinkat(dirFd, encodedName.constData(), 0);
    ::close(dirFd);
    return false;
  }
  const QString now = timestamp();
  const auto header=(now+" INFO UCC "+QString::fromUtf8(UCC_VERSION_FULL)+"; commit="+QString::fromUtf8(UCC_RELEASE)+"; Qt="+QString::fromLatin1(qVersion())+"; PID="+QString::number(QCoreApplication::applicationPid())+"\n"+now+" INFO File logging enabled: DEBUG, INFO, WARNING, CRITICAL, FATAL\n").toUtf8();
  if(s.file.write(header)!=header.size() || !s.file.flush()) {
    s.path.clear();
    s.error=s.file.errorString();
    s.file.close();
    s.writtenBytes=0;
    ::unlinkat(dirFd, encodedName.constData(), 0);
    ::close(dirFd);
    return false;
  }
  s.path=candidatePath;
  s.writtenBytes=header.size();
  s.error.clear();
  pruneFiles(dirFd, dirPath, fileName);
  ::close(dirFd);
  return true;
}
void forward(QtMessageHandler previous,QtMsgType type,const QMessageLogContext &context,const QString &message) {
  if(previous) previous(type,context,message);
  else {const auto console=qFormatLogMessage(type,context,message).toLocal8Bit();std::fwrite(console.constData(),1,console.size(),stderr);std::fputc('\n',stderr);std::fflush(stderr);}
}
void handler(QtMsgType type,const QMessageLogContext &context,const QString &message) {
  auto &s=state();QtMessageHandler previous;
  static thread_local bool writing=false;
  {
    std::lock_guard lock(s.mutex);previous=s.previous;
    if(s.enabled && !writing) {
      writing=true;
      const char *level="DEBUG";
      switch(type) {case QtDebugMsg:break;case QtInfoMsg:level="INFO";break;case QtWarningMsg:level="WARNING";break;case QtCriticalMsg:level="CRITICAL";break;case QtFatalMsg:level="FATAL";break;}
      const QString category=(context.category && std::strcmp(context.category,"default")!=0) ? " ["+QString::fromUtf8(context.category)+"]" : QString();
      const auto record=(timestamp()+" "+level+category+" "+message+"\n").toUtf8();
      if(s.file.isOpen() && s.writtenBytes+record.size()>maxFileBytes) openFile();
      if(s.file.isOpen()) {
        if(s.file.write(record)!=record.size() || !s.file.flush()) {s.error=s.file.errorString();s.file.close();s.writtenBytes=0;}
        else {s.writtenBytes+=record.size();}
      }
      writing=false;
    }
  }
  // Preserve terminal output and any handler installed before ours (including Qt Test).
  forward(previous,type,context,message);
}
bool configure(bool enabled) {
  auto &s=state();std::lock_guard lock(s.mutex);
  if(enabled==s.enabled && (!enabled || s.file.isOpen())) {
    if(enabled) QLoggingCategory::setFilterRules(QStringLiteral("*.debug=true\nqt.*.debug=false"));
    return true;
  }
  if(enabled) {
    if(!openFile()) return false;
    QLoggingCategory::setFilterRules(QStringLiteral("*.debug=true\nqt.*.debug=false"));
    if(!s.enabled) s.previous=qInstallMessageHandler(handler);
    s.enabled=true;
  } else {
    qInstallMessageHandler(s.previous);s.previous=nullptr;s.enabled=false;
    QLoggingCategory::setFilterRules(QString());
    if(s.file.isOpen()) {s.file.write((timestamp()+" INFO File logging stopped\n").toUtf8());s.file.flush();s.file.close();s.writtenBytes=0;}
  }
  return true;
}
}
QString directory() {
  QString base = QStandardPaths::writableLocation(QStandardPaths::AppLocalDataLocation);
  if (!base.isEmpty())
    return base + QStringLiteral("/logs");
  const QString home = QDir::homePath();
  if (!home.isEmpty())
    return home + QStringLiteral("/.local/share/UniwillControlCenter/ucc-gui/logs");
  const QString runtime = QStandardPaths::writableLocation(QStandardPaths::RuntimeLocation);
  if (!runtime.isEmpty())
    return runtime + QStringLiteral("/ucc-gui/logs");
  return QString();
}
bool ensureDirectoryReady(QString *errorOut) {
  QString err;
  const int dirFd = openVerifiedLogsDirFd(directory(), err);
  if (dirFd < 0) {
    if (errorOut) *errorOut = err;
    return false;
  }
  ::close(dirFd);
  return true;
}
QString currentFile() {auto &s=state();std::lock_guard lock(s.mutex);return s.path;}
QString lastError() {auto &s=state();std::lock_guard lock(s.mutex);return s.error;}
bool isEnabled() {auto &s=state();std::lock_guard lock(s.mutex);return s.enabled && s.file.isOpen();}
bool setEnabled(bool enabled) {
  if(readOnlyPreview) return !enabled;
  if(!configure(enabled)) return false;
  QSettings settings("UniwillControlCenter","diagnostics");settings.setValue("saveLogs",enabled);settings.sync();return true;
}
void initialize() {
  if(readOnlyPreview) return;
  configure(QSettings("UniwillControlCenter","diagnostics").value("saveLogs",true).toBool());
}
void shutdown() {configure(false);}
}
