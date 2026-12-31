#pragma once
#include "host.h"
#include <QEventLoop>
#include <QLockFile>
#include <QRect>
#include <QThread>
#include <atomic>
#include <condition_variable>
#include <memory>
#include <mutex>
#include <vector>

namespace QEngine {
class Writer {
    QLockFile lock;

  public:
    QString pending;
    explicit Writer(const QJsonObject &run);
};
} // namespace QEngine
// A single worker owns the socket. The render thread only takes the dirty
// region. Joining the worker drains the final pointer up before handoff.
class RfbClient {
  public:
    struct DirtyRegion {
        int fbWidth, fbHeight, x, y, w, h;
        std::vector<uint8_t> pixels;
    };
    ~RfbClient() { disconnect(); }
    void start(QJsonObject run, std::function<void()> frame, std::function<void(QString)> error);
    void disconnect();
    bool takeDirty(DirtyRegion &, bool full);
    std::pair<int, int> sendPointer(double u, double v, bool down);
    void releasePointer();
    bool flushPointer();
    std::atomic<quint64> updates{0};

  private:
    std::unique_ptr<QThread> thread;
    std::mutex mutex;
    QEventLoop *reader = nullptr; // Worker-owned, published only under mutex.
    void wakeReader();
    QByteArray pixels;
    QSize size;
    QRect dirty;
    struct Event {
        int x, y;
        bool down;
    };
    Event last{};
    QList<Event> queue;
    std::atomic<bool> stopping{false};
    std::condition_variable sent;
};
