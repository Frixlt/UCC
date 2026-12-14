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
void pruneFiles() {
  auto &s=state();const auto files=QDir(directory()).entryInfoList({"ucc-gui-*.log"},QDir::Files,QDir::Time|QDir::Reversed);
  int remaining=files.size();for(const auto &file:files) {
    if(remaining<=maxFiles) break;
    if(file.absoluteFilePath()!=s.path && QFile::remove(file.absoluteFilePath())) --remaining;
  }
}
bool openFile() {
  auto &s=state();s.file.close();s.writtenBytes=0;s.path.clear();
  const QString dirPath = directory();
  if(!QDir().mkpath(dirPath)) {s.error="Cannot create the logs directory: "+dirPath;return false;}
  if(!QFile::setPermissions(dirPath, QFileDevice::ReadOwner|QFileDevice::WriteOwner|QFileDevice::ExeOwner)) {
    s.error="Cannot set permissions on the logs directory: "+dirPath;return false;
  }
  const QString candidatePath = dirPath+"/ucc-gui-"+QDateTime::currentDateTime().toString("yyyyMMdd-HHmmss-zzz")+"-"+QString::number(QCoreApplication::applicationPid())+"-"+QString::number(++s.sequence)+".log";
  const QByteArray encodedPath = QFile::encodeName(candidatePath);
  const int fd = ::open(encodedPath.constData(), O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0600);
  if(fd < 0) {s.path.clear();s.error=QString::fromLocal8Bit(std::strerror(errno));return false;}
  s.file.setFileName(candidatePath);
  if(!s.file.open(fd, QIODevice::WriteOnly, QFileDevice::AutoCloseHandle)) {
    s.path.clear();
    s.error=s.file.errorString();
    ::close(fd);
    return false;
  }
  const QString now = timestamp();
  const auto header=(now+" INFO UCC "+QString::fromUtf8(UCC_VERSION_FULL)+"; commit="+QString::fromUtf8(UCC_RELEASE)+"; Qt="+QString::fromLatin1(qVersion())+"; PID="+QString::number(QCoreApplication::applicationPid())+"\n"+now+" INFO File logging enabled: DEBUG, INFO, WARNING, CRITICAL, FATAL\n").toUtf8();
  if(s.file.write(header)!=header.size() || !s.file.flush()) {s.path.clear();s.error=s.file.errorString();s.file.close();s.writtenBytes=0;return false;}
  s.path=candidatePath;
  s.writtenBytes=header.size();
  s.error.clear();pruneFiles();return true;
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
  if (base.isEmpty()) {
    const QString home = QDir::homePath();
    if (!home.isEmpty())
      return home + QStringLiteral("/.local/share/UniwillControlCenter/ucc-gui/logs");
    return QDir::tempPath() + QLatin1Char('/') +
           QStringLiteral("ucc-gui-%1/logs").arg(static_cast<qulonglong>(::getuid()));
  }
  return base + QStringLiteral("/logs");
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
