// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include <QWidget>
#include <QWindow>
#ifdef UCC_HAVE_KWINDOWSYSTEM
#include <KWindowSystem>
#endif
namespace ucc {
inline QString takeActivationToken() {
  const auto token=qEnvironmentVariable("XDG_ACTIVATION_TOKEN");
  qunsetenv("XDG_ACTIVATION_TOKEN");return token;
}
inline void activateGuiWindow(QWidget *window,const QString &token) {
  if(!window) return;
  window->setWindowState(window->windowState() & ~Qt::WindowMinimized);
  window->show();window->raise();
#ifdef UCC_HAVE_KWINDOWSYSTEM
  if(KWindowSystem::isPlatformWayland() || KWindowSystem::isPlatformX11()) {
    if(auto *handle=window->windowHandle()) {
      if(!token.isEmpty()) KWindowSystem::setCurrentXdgActivationToken(token);
      KWindowSystem::activateWindow(handle);return;
    }
  }
#else
  if(!token.isEmpty()) qputenv("XDG_ACTIVATION_TOKEN", token.toUtf8());
#endif
  window->activateWindow();
  if(auto *handle=window->windowHandle()) handle->requestActivate();
#ifndef UCC_HAVE_KWINDOWSYSTEM
  if(!token.isEmpty()) qunsetenv("XDG_ACTIVATION_TOKEN");
#endif
}
}
