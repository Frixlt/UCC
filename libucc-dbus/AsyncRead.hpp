// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include "DbusConstants.hpp"
#include "PreviewMode.hpp"
#include "UccdClient.hpp"

#include <QDBusConnection>
#include <QDBusMessage>
#include <QDBusPendingCallWatcher>
#include <QMetaObject>
#include <QObject>
#include <QPointer>
#include <QStringList>
#include <QVariantMap>
#include <functional>
#include <memory>
#include <optional>
#include <utility>

namespace ucc {
// Watchers belong to the consumer (or self-clean when consumer == nullptr),
// so destroying a tab discards its late replies without leaking watchers.
inline void readUccdAsync(QObject *consumer, const QString &method, const QVariantList &args,
                          std::function<void(std::optional<QVariant>)> ready)
{
  if (!mayDispatchUccdMethod(method)) {
    if (ready) ready(std::nullopt);
    return;
  }
  const ResolvedDbusTarget target = resolveDbusTarget();
  auto message = QDBusMessage::createMethodCall(target.serviceName, dbusPath(),
                                                dbusInterface(), method);
  if (!args.isEmpty())
    message.setArguments(args);
  message.setAutoStartService(false);
  auto *watcher = new QDBusPendingCallWatcher(
    target.bus().asyncCall(message, methodTimeoutMs(method)), consumer);
  QObject *context = consumer ? consumer : static_cast<QObject *>(watcher);
  const bool hasConsumer = (consumer != nullptr);
  QPointer<QObject> guard(consumer);
  auto handleFinished = [ready = std::move(ready), guard, hasConsumer](QDBusPendingCallWatcher *done) {
    const auto reply = done->reply();
    done->deleteLater();
    if (hasConsumer && !guard) return;
    if (!ready) return;
    const QVariantList replyArgs = reply.arguments();
    if (reply.type() == QDBusMessage::ErrorMessage || replyArgs.isEmpty()) ready(std::nullopt);
    else ready(replyArgs.front());
  };
  if (watcher->isFinished()) {
    QPointer<QDBusPendingCallWatcher> wGuard(watcher);
    QMetaObject::invokeMethod(context, [wGuard, fn = std::move(handleFinished)]() mutable {
      if (wGuard) fn(wGuard.data());
    }, Qt::QueuedConnection);
  } else {
    QObject::connect(watcher, &QDBusPendingCallWatcher::finished, context, std::move(handleFinished),
                     Qt::SingleShotConnection);
  }
}

inline void readUccdBatch(QObject *consumer, const QStringList &methods,
                          std::function<void(QVariantMap)> ready)
{
  if (methods.isEmpty()) {
    if (ready) ready({});
    return;
  }
  // Limit per-batch concurrent D-Bus calls below the daemon's 8-per-sender Polkit read cap
  // so multi-metric refreshes do not trigger spurious transient auth rejections (`TA-16`).
  static constexpr qsizetype kMaxBatchInFlight = 4;
  struct BatchState : std::enable_shared_from_this<BatchState> {
    QPointer<QObject> consumer;
    bool hasConsumer = false;
    QStringList methods;
    std::function<void(QVariantMap)> ready;
    QVariantMap values;
    qsizetype nextIndex = 0;
    qsizetype remaining = 0;
    qsizetype inFlight = 0;
    bool pumping = false;

    void pump() {
      if (pumping) return;
      pumping = true;
      while (inFlight < kMaxBatchInFlight && nextIndex < methods.size()) {
        if (hasConsumer && !consumer) {
          pumping = false;
          return;
        }
        const QString method = methods.at(nextIndex++);
        ++inFlight;
        readUccdAsync(consumer.data(), method, {}, [self = shared_from_this(), method](std::optional<QVariant> value) {
          --self->inFlight;
          if (value) self->values.insert(method, std::move(*value));
          if (--self->remaining == 0) {
            if (self->ready) self->ready(std::move(self->values));
          } else if (!self->pumping) {
            self->pump();
          }
        });
      }
      pumping = false;
    }
  };
  auto state = std::make_shared<BatchState>();
  state->consumer = consumer;
  state->hasConsumer = (consumer != nullptr);
  state->methods = methods;
  state->ready = std::move(ready);
  state->remaining = methods.size();
  state->pump();
}
}
