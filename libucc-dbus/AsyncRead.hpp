// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once
#include "DbusConstants.hpp"
#include "PreviewMode.hpp"
#include "UccdClient.hpp"

#include <QAbstractEventDispatcher>
#include <QCoreApplication>
#include <QDBusConnection>
#include <QDBusMessage>
#include <QDBusPendingCallWatcher>
#include <QMetaObject>
#include <QObject>
#include <QPointer>
#include <QStringList>
#include <QThread>
#include <QVariantMap>
#include <cstdint>
#include <deque>
#include <functional>
#include <memory>
#include <optional>
#include <utility>

namespace ucc {
namespace detail {
inline constexpr qsizetype kMaxGlobalAsyncReadsInFlight = 6;
inline constexpr std::size_t kMaxQueuedAsyncReads = 128;

struct PendingAsyncRead {
  QPointer<QObject> consumer;
  bool hasConsumer = false;
  QString method;
  QVariantList args;
  std::function<void(std::optional<QVariant>)> ready;
};

struct AsyncReadScheduler {
  std::deque<PendingAsyncRead> queue;
  qsizetype inFlight = 0;
  std::uint64_t generation = 0;
  bool pumping = false;

  static AsyncReadScheduler &instance()
  {
    thread_local AsyncReadScheduler scheduler;
    return scheduler;
  }

  static void deliverNullopt(PendingAsyncRead req)
  {
    if ((req.hasConsumer && !req.consumer) || !req.ready) return;
    QObject *ctx = req.hasConsumer ? req.consumer.data() : QAbstractEventDispatcher::instance();
    if (ctx && !QCoreApplication::closingDown()) {
      QMetaObject::invokeMethod(
        ctx,
        [ready = std::move(req.ready), guard = req.consumer, hasConsumer = req.hasConsumer]() {
          if (hasConsumer && !guard) return;
          ready(std::nullopt);
        },
        Qt::QueuedConnection);
    } else {
      req.ready(std::nullopt);
    }
  }

  void cancelQueued()
  {
    ++generation;
    std::deque<PendingAsyncRead> cancelled;
    cancelled.swap(queue);
    for (auto &req : cancelled) {
      deliverNullopt(std::move(req));
    }
  }

  void enqueue(PendingAsyncRead req)
  {
    for (auto it = queue.begin(); it != queue.end();) {
      if (it->hasConsumer && !it->consumer) {
        it = queue.erase(it);
      } else {
        ++it;
      }
    }
    std::deque<PendingAsyncRead> droppedItems;
    while (queue.size() >= kMaxQueuedAsyncReads) {
      droppedItems.push_back(std::move(queue.front()));
      queue.pop_front();
    }
    queue.push_back(std::move(req));
    pump();
    for (auto &dropped : droppedItems) {
      deliverNullopt(std::move(dropped));
    }
  }

  void releaseSlotAndPump()
  {
    if (inFlight > 0) --inFlight;
    if (!QCoreApplication::closingDown()) pump();
  }

  void dispatch(PendingAsyncRead req)
  {
    Q_ASSERT(!req.consumer || req.consumer->thread() == QThread::currentThread());
    if (req.hasConsumer && !req.consumer) {
      if (!QCoreApplication::closingDown()) pump();
      return;
    }
    const ResolvedDbusTarget target = resolveDbusTarget();
    auto message = QDBusMessage::createMethodCall(target.serviceName, dbusPath(),
                                                  dbusInterface(), req.method);
    if (!req.args.isEmpty())
      message.setArguments(req.args);
    message.setAutoStartService(false);
    auto *watcher = new QDBusPendingCallWatcher(
      target.bus().asyncCall(message, methodTimeoutMs(req.method)), req.consumer.data());
    QObject *context = req.consumer ? req.consumer.data() : static_cast<QObject *>(watcher);
    const bool hasConsumer = req.hasConsumer;
    QPointer<QObject> guard = req.consumer;
    ++inFlight;
    auto released = std::make_shared<bool>(false);
    auto releaseOnce = [released]() {
      if (!*released) {
        *released = true;
        AsyncReadScheduler::instance().releaseSlotAndPump();
      }
    };
    QObject::connect(watcher, &QObject::destroyed, [releaseOnce]() { releaseOnce(); });
    auto handleFinished = [ready = std::move(req.ready), guard, hasConsumer, releaseOnce](QDBusPendingCallWatcher *done) {
      const auto reply = done->reply();
      releaseOnce();
      done->deleteLater();
      if (hasConsumer && !guard) return;
      if (!ready) return;
      const QVariantList replyArgs = reply.arguments();
      if (reply.type() == QDBusMessage::ErrorMessage || replyArgs.isEmpty()) ready(std::nullopt);
      else ready(replyArgs.front());
    };
    if (watcher->isFinished()) {
      QPointer<QDBusPendingCallWatcher> wGuard(watcher);
      QMetaObject::invokeMethod(context, [wGuard, fn = std::move(handleFinished), releaseOnce]() mutable {
        if (wGuard) fn(wGuard.data());
        else releaseOnce();
      }, Qt::QueuedConnection);
    } else {
      QObject::connect(watcher, &QDBusPendingCallWatcher::finished, context, std::move(handleFinished),
                       Qt::SingleShotConnection);
    }
  }

  void pump()
  {
    if (pumping || QCoreApplication::closingDown()) return;
    pumping = true;
    while (inFlight < kMaxGlobalAsyncReadsInFlight && !queue.empty()) {
      PendingAsyncRead next = std::move(queue.front());
      queue.pop_front();
      if (next.hasConsumer && !next.consumer) continue;
      dispatch(std::move(next));
    }
    pumping = false;
  }
};
} // namespace detail

// Watchers belong to the consumer (or self-clean when consumer == nullptr),
// so destroying a tab discards its late replies without leaking watchers.
// Dispatches are serialized through a process-wide concurrency cap (`< 8` per sender)
// so simultaneous startup/reconnect refreshes never trip `uccd`'s Read quota.
inline void readUccdAsync(QObject *consumer, const QString &method, const QVariantList &args,
                          std::function<void(std::optional<QVariant>)> ready)
{
  if (!mayDispatchUccdMethod(method)) {
    if (ready) ready(std::nullopt);
    return;
  }
  detail::AsyncReadScheduler::instance().enqueue(detail::PendingAsyncRead{
    QPointer<QObject>(consumer),
    consumer != nullptr,
    method,
    args,
    std::move(ready),
  });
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
  static constexpr qsizetype kMaxInFlight = 4;
  struct BatchState {
    QVariantMap values;
    QStringList methods;
    qsizetype nextIndex = 0;
    qsizetype remaining = 0;
    std::uint64_t generation = 0;
    bool hasConsumer = false;
    QPointer<QObject> guard;
    std::function<void(QVariantMap)> ready;

    void launchNext(const std::shared_ptr<BatchState> &self)
    {
      if (hasConsumer && !guard) return;
      if (detail::AsyncReadScheduler::instance().generation != generation) {
        const qsizetype unlaunched = methods.size() - nextIndex;
        nextIndex = methods.size();
        remaining -= unlaunched;
        if (remaining <= 0) {
          if (auto cb = std::exchange(ready, {})) cb(values);
        }
        return;
      }
      if (nextIndex >= methods.size()) return;
      const QString method = methods.at(nextIndex++);
      readUccdAsync(guard.data(), method, {}, [self, method](std::optional<QVariant> value) {
        if (self->hasConsumer && !self->guard) return;
        if (value) self->values.insert(method, *value);
        if (detail::AsyncReadScheduler::instance().generation != self->generation) {
          const qsizetype unlaunched = self->methods.size() - self->nextIndex;
          self->nextIndex = self->methods.size();
          self->remaining -= unlaunched;
        }
        if (--self->remaining <= 0) {
          if (auto cb = std::exchange(self->ready, {})) cb(self->values);
          return;
        }
        self->launchNext(self);
      });
    }
  };
  auto state = std::make_shared<BatchState>();
  state->methods = methods;
  state->remaining = methods.size();
  state->generation = detail::AsyncReadScheduler::instance().generation;
  state->hasConsumer = (consumer != nullptr);
  state->guard = QPointer<QObject>(consumer);
  state->ready = std::move(ready);
  const qsizetype initial = qMin<qsizetype>(kMaxInFlight, methods.size());
  for (qsizetype i = 0; i < initial; ++i)
    state->launchNext(state);
}
} // namespace ucc
