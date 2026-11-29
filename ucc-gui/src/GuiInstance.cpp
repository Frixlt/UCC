// SPDX-License-Identifier: GPL-3.0-or-later
#include "GuiInstance.hpp"
#include "WindowActivation.hpp"
#include <QDBusConnection>
#include <QDBusConnectionInterface>
#include <QDBusMessage>
#include <QDBusError>
#include <QDebug>
#include <utility>

namespace ucc {
namespace {
#ifdef UCC_READ_ONLY_PREVIEW
constexpr auto service = "com.uniwill.UccGuiPreview";
constexpr auto path = "/com/uniwill/UccGuiPreview";
#else
constexpr auto service = "com.uniwill.UccGui";
constexpr auto path = "/com/uniwill/UccGui";
#endif
constexpr auto interfaceName = "com.uniwill.UccGui";
}

GuiInstance::~GuiInstance() {
  if (m_primary) {
    auto bus = QDBusConnection::sessionBus();
    bus.unregisterService(service);
    bus.unregisterObject(path);
  }
}

GuiInstance::Result GuiInstance::startOrActivate(bool startMinimized) {
  if (m_primary) return Result::Primary;
  const auto token=takeActivationToken();
  auto bus = QDBusConnection::sessionBus();
  if (!bus.isConnected()) {
    qWarning() << "Cannot register the GUI session endpoint:" << bus.lastError().message();
    return Result::Error;
  }

  for (int attempt = 0; attempt < 2; ++attempt) {
    if (!bus.registerObject(path, this, QDBusConnection::ExportAllSlots)) {
      qWarning() << "Cannot register the GUI session endpoint:" << bus.lastError().message();
      return Result::Error;
    }
    // D-Bus ownership is atomic, including simultaneous launches. Claim it before
    // constructing MainWindow or any hardware client.
    if (bus.registerService(service)) {
      m_primary = true;
      if (!startMinimized && !token.isEmpty()) {
        m_activationToken = token;
        m_activationPending = true;
      } else {
        m_activationToken.clear();
        m_activationPending = false;
      }
      return Result::Primary;
    }
    bus.unregisterObject(path);
    if (startMinimized) {
      auto *iface = bus.interface();
      if (!iface) {
        qWarning() << "Could not check existing GUI instance: missing session bus interface";
        return Result::Error;
      }
      const auto registered = iface->isServiceRegistered(QLatin1String(service));
      if (!registered.isValid()) {
        qWarning() << "Could not check existing GUI instance:" << registered.error().message();
        return Result::Error;
      }
      if (registered.value()) {
        return Result::ActivatedExisting;
      }
      if (attempt == 0) {
        continue;
      }
      qWarning() << "Could not register or locate an existing GUI instance";
      return Result::Error;
    }
    auto request = QDBusMessage::createMethodCall(
      QLatin1String(service), QLatin1String(path), QLatin1String(interfaceName),
      token.isEmpty() ? QStringLiteral("Activate") : QStringLiteral("ActivateWithToken"));
    request.setAutoStartService(false);
    if (!token.isEmpty()) request.setArguments({token});
    auto reply = bus.call(request, QDBus::Block, 3000);
    if (reply.type() == QDBusMessage::ErrorMessage && reply.errorName() == QLatin1String("org.freedesktop.DBus.Error.UnknownMethod") && !token.isEmpty()) {
      request = QDBusMessage::createMethodCall(
        QLatin1String(service), QLatin1String(path), QLatin1String(interfaceName), QStringLiteral("Activate"));
      request.setAutoStartService(false);
      reply=bus.call(request,QDBus::Block,3000);
    }
    if (reply.type() == QDBusMessage::ErrorMessage) {
      if ((reply.errorName() == QLatin1String("org.freedesktop.DBus.Error.NameHasNoOwner") ||
           reply.errorName() == QLatin1String("org.freedesktop.DBus.Error.ServiceUnknown")) &&
          attempt == 0) {
        continue;
      }
      qWarning() << "Could not activate the existing GUI:" << reply.errorMessage();
      return Result::Error;
    }
    return Result::ActivatedExisting;
  }
  return Result::Error;
}

void GuiInstance::setWindow(QWidget *window) {
  m_window = window;
  if (m_activationPending) {
    const QString token = std::move(m_activationToken);
    ActivateWithToken(token);
  }
}

void GuiInstance::Activate() { ActivateWithToken({}); }
void GuiInstance::ActivateWithToken(const QString &token) {
  m_activationPending = !m_window;
  m_activationToken=token;
  if (!m_window) return;
  activateGuiWindow(m_window,token);
  m_activationToken.clear();
}
}
