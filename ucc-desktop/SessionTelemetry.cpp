// SPDX-License-Identifier: GPL-3.0-or-later
#include "SessionTelemetry.hpp"
#include <QFile>
#include <QDir>
#include <QJsonArray>
#include <QDateTime>
#include <QRegularExpression>
#include <optional>
#include <cerrno>
#include <cmath>
#include <cstdlib>
#include <algorithm>
#include <dirent.h>
#include <fcntl.h>
#include <poll.h>
#include <string_view>
#include <sys/stat.h>
#include <unistd.h>

namespace ucc {
namespace {
QString readFd(int fd) {
  struct stat st{};
  if(fstat(fd,&st)!=0 || !S_ISREG(st.st_mode)) return QString();
  QByteArray data;
  char buffer[4096];
  int eagainRetries = 0;
  while(data.size()<4096) {
    const ssize_t n=::read(fd,buffer,static_cast<size_t>(4096-data.size()));
    if(n>0) data.append(buffer,n);
    else if(n==0) break;
    else if(errno==EINTR) continue;
    else if(errno==EAGAIN || errno==EWOULDBLOCK) {
      if(eagainRetries++<3) {
        struct pollfd pfd{fd,POLLIN,0};
        ::poll(&pfd,1,10);
        continue;
      }
      if(!data.isEmpty()) break;
      return QString();
    }
    else return QString();
  }
  return QString::fromUtf8(data).trimmed();
}
QString readAt(int dirfd,const char *name) {
  const int fd=openat(dirfd,name,O_RDONLY|O_NOFOLLOW|O_NONBLOCK|O_CLOEXEC|O_NOCTTY);
  if(fd<0) return QString();
  const QString result=readFd(fd);
  close(fd);
  return result;
}
int openOwnedProcDir(const QString &procRoot,qint64 pid,uid_t uid,pid_t self) {
  if(uid==0 || pid<=1 || pid==self) return -1;
  const QByteArray path=QFile::encodeName(procRoot+"/"+QString::number(pid));
  const int dirfd=open(path.constData(),O_RDONLY|O_DIRECTORY|O_NOFOLLOW|O_CLOEXEC);
  if(dirfd<0) return -1;
  struct stat st{};
  if(fstat(dirfd,&st)!=0 || st.st_uid!=uid) {close(dirfd);return -1;}
  return dirfd;
}
}
QString SessionReader::read(const QString &path) {
  const QByteArray encoded=QFile::encodeName(path);
  const int fd=open(encoded.constData(),O_RDONLY|O_NOFOLLOW|O_NONBLOCK|O_CLOEXEC|O_NOCTTY);
  if(fd<0) return QString();
  const QString result=readFd(fd);
  close(fd);
  return result;
}
namespace {
std::optional<double> number(const QString &path) {bool ok=false;const double value=SessionReader::read(path).toDouble(&ok);return ok && std::isfinite(value) ? std::optional(value) : std::nullopt;}
QJsonValue value(std::optional<double> number) {return number ? QJsonValue(*number) : QJsonValue(QJsonValue::Null);}
std::optional<quint64> parseStatStartTime(const QString &stat) {
  const auto close=stat.lastIndexOf(')');
  if(close<0) return std::nullopt;
  const QStringView tail=QStringView(stat).sliced(close+1);
  qsizetype pos=0,len=tail.size();
  for(int field=0;field<=19;++field) {
    while(pos<len && tail[pos]==' ') ++pos;
    const qsizetype start=pos;
    while(pos<len && tail[pos]!=' ') ++pos;
    if(start==pos) return std::nullopt;
    const QStringView token=tail.sliced(start,pos-start);
    if(field==0 && (token==u"Z" || token==u"X")) return std::nullopt;
    if(field==19) {
      bool ok=false;const quint64 v=token.toULongLong(&ok);
      return (ok && v) ? std::optional(v) : std::nullopt;
    }
  }
  return std::nullopt;
}
bool holdsNvidiaDeviceFromDir(int procDirFd,const QString &nvidiaPrefix) {
  const int rawFd=openat(procDirFd,"fd",O_RDONLY|O_DIRECTORY|O_NOFOLLOW|O_CLOEXEC);
  if(rawFd<0) return false;
  DIR *dir=fdopendir(rawFd);
  if(!dir) {close(rawFd);return false;}
  const int dfd=dirfd(dir);
  const QByteArray prefixBytes=QFile::encodeName(nvidiaPrefix);
  const std::string_view prefix(prefixBytes.constData(),static_cast<size_t>(prefixBytes.size()));
  char buffer[4096];
  bool found=false;
  while(const dirent *entry=readdir(dir)) {
    if(entry->d_name[0]=='.' && (entry->d_name[1]=='\0' || (entry->d_name[1]=='.' && entry->d_name[2]=='\0'))) continue;
    const ssize_t size=readlinkat(dfd,entry->d_name,buffer,sizeof(buffer)-1);
    if(size<=0 || static_cast<size_t>(size)>=sizeof(buffer)-1) continue;
    const std::string_view target(buffer,static_cast<size_t>(size));
    if(!target.starts_with(prefix)) continue;
    const std::string_view suffix=target.substr(prefix.size());
    if(suffix=="ctl" || suffix=="-uvm" || suffix=="-uvm-tools" || suffix=="-modeset" ||
       (!suffix.empty() && std::all_of(suffix.begin(),suffix.end(),[](unsigned char c){return c>='0' && c<='9';}))) {
      found=true;
      break;
    }
  }
  closedir(dir);
  return found;
}
}
QJsonObject SessionReader::processIdentity(qint64 pid) const {
  if(getuid()==0 || geteuid()==0) return {};
  const int dirfd=openOwnedProcDir(m_paths.proc,pid,getuid(),getpid());
  if(dirfd<0) return {};
  const auto start=parseStatStartTime(readAt(dirfd,"stat"));
  if(!start) {close(dirfd);return {};}
  const auto name=readAt(dirfd,"comm").left(256);
  close(dirfd);
  return {{"pid",pid},{"startTime",QString::number(*start)},{"name",name.isEmpty() ? QString("unknown") : name}};
}
bool SessionReader::holdsNvidiaDevice(qint64 pid) const {
  if(getuid()==0 || geteuid()==0) return false;
  const int procDirFd=openOwnedProcDir(m_paths.proc,pid,getuid(),getpid());
  if(procDirFd<0) return false;
  const bool found=holdsNvidiaDeviceFromDir(procDirFd,m_paths.nvidiaPrefix);
  close(procDirFd);
  return found;
}
QJsonObject SessionReader::snapshot(bool includeProcesses) const {
  QJsonArray batteries,cards,processes;
  for(const auto &name:QDir(m_paths.supplies).entryList(QDir::Dirs|QDir::NoDotAndDotDot,QDir::Name)) {
    const auto path=m_paths.supplies+"/"+name;
    if(read(path+"/type")!="Battery" || read(path+"/scope")=="Device" || read(path+"/present")=="0") continue;
    auto capacity=number(path+"/capacity");if(capacity && (*capacity<0 || *capacity>100)) capacity.reset();
    auto watts=number(path+"/power_now");
    if(watts) *watts=std::abs(*watts)/1e6;
    else {const auto amps=number(path+"/current_now"),volts=number(path+"/voltage_now");if(amps && volts) watts=std::abs(*amps)*std::abs(*volts)/1e12;}
    if(watts && !std::isfinite(*watts)) watts.reset();
    batteries.append(QJsonObject{{"name",name},{"capacity",value(capacity)},{"status",read(path+"/status")},{"powerWatts",value(watts)}});
  }
  bool anyActive=false,anyUnknown=false;
  for(const auto &name:QDir(m_paths.pci).entryList(QDir::Dirs|QDir::NoDotAndDotDot,QDir::Name)) {
    const auto path=m_paths.pci+"/"+name;
    if(read(path+"/vendor")!="0x10de" || !read(path+"/class").startsWith("0x03")) continue;
    const auto status=read(path+"/power/runtime_status");
    anyActive |= status=="active";anyUnknown |= status!="active" && status!="suspended" && status!="off";
    cards.append(QJsonObject{{"pci",name},{"status",status.isEmpty() ? "unknown" : status}});
  }
  const QString state=cards.isEmpty() ? "unavailable" : anyActive ? "active" : anyUnknown ? "unknown" : "suspended";
  bool truncated=false;
  bool processesSampled=includeProcesses;
  if(includeProcesses && (anyActive || anyUnknown)) {
    const uid_t uid=getuid();const uid_t euid=geteuid();const pid_t self=getpid();
    const QByteArray procPath=QFile::encodeName(m_paths.proc);
    if(uid==0 || euid==0) {
      processesSampled=false;
    } else {
      const int procFd=open(procPath.constData(),O_RDONLY|O_DIRECTORY|O_NOFOLLOW|O_CLOEXEC);
      if(procFd<0) {
        processesSampled=false;
      } else if(DIR *dir=fdopendir(procFd)) {
        while(const dirent *entry=readdir(dir)) {
          if(QThread::currentThread()->isInterruptionRequested()) {processesSampled=false;break;}
          if(entry->d_name[0]<'0' || entry->d_name[0]>'9') continue;
          char *end=nullptr;const qint64 pid=std::strtoll(entry->d_name,&end,10);
          if(!end || *end!='\0') continue;
          const int pidDirFd=openOwnedProcDir(m_paths.proc,pid,uid,self);
          if(pidDirFd<0) continue;
          const bool heldBefore=holdsNvidiaDeviceFromDir(pidDirFd,m_paths.nvidiaPrefix);
          if(!heldBefore) {close(pidDirFd);continue;}
          const auto beforeStart=parseStatStartTime(readAt(pidDirFd,"stat"));
          if(!beforeStart || !holdsNvidiaDeviceFromDir(pidDirFd,m_paths.nvidiaPrefix)) {close(pidDirFd);continue;}
          const auto afterStart=parseStatStartTime(readAt(pidDirFd,"stat"));
          if(!afterStart || *afterStart!=*beforeStart) {close(pidDirFd);continue;}
          const auto name=readAt(pidDirFd,"comm").left(256);
          close(pidDirFd);
          const QJsonObject after{{"pid",pid},{"startTime",QString::number(*afterStart)},{"name",name.isEmpty() ? QString("unknown") : name}};
          if(processes.size()>=512) {truncated=true;break;}
          processes.append(after);
        }
        closedir(dir);
      } else {
        close(procFd);
        processesSampled=false;
      }
    }
  }
  return {{"batteries",batteries},{"gpuCards",cards},{"gpuState",state},{"processes",processes},
    {"processesSampled",processesSampled},{"truncated",truncated},{"timestamp",QDateTime::currentMSecsSinceEpoch()}};
}
DesktopMonitor::DesktopMonitor(bool idlePolling,SessionPaths paths,QObject *parent)
  :QObject(parent),m_idlePolling(idlePolling) {
  auto *worker=new SessionSampler(std::move(paths));worker->moveToThread(&m_thread);
  connect(&m_thread,&QThread::finished,worker,&QObject::deleteLater);
  connect(this,&DesktopMonitor::requested,worker,&SessionSampler::sample);
  connect(worker,&SessionSampler::ready,this,[this](const QJsonObject &snapshot) {
    m_busy=false;m_snapshot=snapshot;emit updated(snapshot);
    if(m_again) {const bool processes=m_active || m_againProcesses;m_again=false;m_againProcesses=false;request(processes);}
  });
  connect(&m_timer,&QTimer::timeout,this,&DesktopMonitor::refresh);m_thread.start();
  if(m_idlePolling) {m_timer.start(30000);refresh();}
}
DesktopMonitor::~DesktopMonitor() {m_timer.stop();m_thread.requestInterruption();m_thread.quit();m_thread.wait();}
void DesktopMonitor::setActive(bool active) {
  if(m_active==active) return;
  m_active=active;
  if(active) {m_timer.start(2000);refresh();}
  else if(m_idlePolling) m_timer.start(30000);else m_timer.stop();
}
void DesktopMonitor::refresh() {request(m_active);}
void DesktopMonitor::refreshProcesses() {request(true);}
void DesktopMonitor::request(bool processes) {
  if(m_busy) {m_again=true;m_againProcesses |= processes;return;}
  m_busy=true;emit requested(processes);
}
QString batterySummary(const QJsonObject &snapshot) {
  QStringList parts;
  for(const auto &value:snapshot["batteries"].toArray()) {
    const auto b=value.toObject();QString text=b["name"].toString()+": ";
    text+=b["capacity"].isDouble() ? QString::number(b["capacity"].toDouble(),'f',0)+"%" : QString("—");
    text+=" · "+b["status"].toString("Unknown");
    if(b["powerWatts"].isDouble()) text+=" · "+QString(b["status"]=="Charging" ? "+" : b["status"]=="Discharging" ? "−" : "")+QString::number(b["powerWatts"].toDouble(),'f',1)+" W";
    parts<<text;
  }
  return parts.isEmpty() ? QString("Battery data unavailable") : parts.join("\n");
}
}
