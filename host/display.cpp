#include "Layout.hpp"
#include "RfbClient.hpp"
#include "host.h"
#include <QTcpSocket>
#include <QtCore>
#include <algorithm>

namespace QEngine {
namespace {
void send(QTcpSocket &s, QByteArray bytes) {
    if (s.write(bytes) != bytes.size())
        throw Error{"write_failed"};
    QDeadlineTimer d(1000);
    while (s.bytesToWrite())
        if (d.hasExpired() || !s.waitForBytesWritten(d.remainingTime()))
            throw Error{"write_timeout"};
}
struct Rfb {
    QTcpSocket s;
    QDeadlineTimer deadline{6000};
    int width, height;
    QLockFile lock;
    std::function<void()> pump;
    QEventLoop *reader = nullptr;
    QByteArray take(int n) {
        QByteArray result;
        while (result.size() < n) {
            if (pump)
                pump();
            if (!s.bytesAvailable() && !deadline.hasExpired()) {
                if (reader && s.state() == QAbstractSocket::ConnectedState) {
                    reader->exec();
                    continue;
                }
                if (!reader)
                    s.waitForReadyRead(deadline.remainingTime());
            }
            if (deadline.hasExpired() || !s.bytesAvailable())
                throw Error{"display_timeout"};
            result += s.read(n - result.size());
        }
        return result;
    }
    int byte() { return quint8(take(1)[0]); }
    int word() { return qFromBigEndian<quint16>(take(2).data()); }
    int integer() { return qFromBigEndian<qint32>(take(4).data()); }
    explicit Rfb(const QJsonObject &r, bool stream = false)
        : lock(r["directory"].toString() + "/display.lock") {
        bool legacy = r.contains("legacy");
        if (legacy && !lock.tryLock())
            throw Error{"display_busy"};
        s.connectToHost(QHostAddress::LocalHost, r[legacy ? "legacy" : "vnc"].toInt());
        if (!s.waitForConnected(1500))
            throw Error{"display_unavailable"};
        auto greeting = take(12);
        if (!greeting.startsWith("RFB 003."))
            throw Error{"invalid_rfb"};
        int minor = greeting.mid(8, 3).toInt();
        if (minor >= 7) {
            send(s, minor >= 8 ? "RFB 003.008\n" : "RFB 003.007\n");
            if (!take(byte()).contains(char(1)))
                throw Error{"rfb_auth"};
            send(s, "\1");
            if (minor >= 8 && integer() != 0)
                throw Error{"rfb_auth"};
        } else {
            send(s, "RFB 003.003\n");
            if (integer() != 1)
                throw Error{"rfb_auth"};
        }
        send(s, "\1");
        width = word();
        height = word();
        if (!width || !height || width > 8192 || height > 8192)
            throw Error{"inactive_display"};
        take(16);
        int len = integer();
        if (len < 0 || len > 65536)
            throw Error{"invalid_rfb"};
        take(len);
        // Qt 5.9 and 5.12 require a 32-bit client and a cursor encoding.
        send(s, QByteArray::fromHex("00000000 20180001 00ff00ff00ff 100800 000000"));
        send(s, QByteArray::fromHex(stream && !legacy ? "02000003 00000000 ffffff11 ffffff21"
                                                      : "02000002 00000000 ffffff11"));
    }
    void pointer(int x, int y, bool down) {
        QByteArray b;
        QDataStream stream(&b, QIODevice::WriteOnly);
        stream << quint8(5) << quint8(down) << quint16(x) << quint16(y);
        send(s, b);
    }
    using Update = std::function<void(QSize, QRect, QByteArray)>;
    QByteArray frame(Update update = {}, bool incremental = false) {
        QByteArray b;
        QDataStream stream(&b, QIODevice::WriteOnly);
        stream << quint8(3) << quint8(incremental) << quint32(0) << quint16(width) << quint16(height);
        send(s, b);
        QByteArray rgb(update ? 0 : width * height * 3, 0);
        for (;;) {
            int type = byte();
            if (type == 2)
                continue;
            if (type == 3) {
                take(3);
                int n = integer();
                if (n < 0 || n > 1048576)
                    throw Error{"invalid_rfb"};
                take(n);
                continue;
            }
            if (type != 0)
                throw Error{"unexpected_rfb"};
            byte();
            int count = word();
            bool pixels = false;
            while (count--) {
                int x = word(), y = word(), w = word(), h = word(), encoding = integer();
                if (encoding == -239 && w <= 1024 && h <= 1024) {
                    take(w * h * 4 + ((w + 7) / 8) * h);
                    continue;
                }
                if (encoding == -223 && update && w && h && w <= 8192 && h <= 8192) {
                    width = w;
                    height = h;
                    return {};
                }
                if (encoding || x + w > width || y + h > height)
                    throw Error{"invalid_rectangle"};
                auto data = take(w * h * 4);
                if (update) {
                    for (int i = 0; i < data.size(); i += 4) {
                        std::swap(data.data()[i], data.data()[i + 2]);
                        data[i + 3] = char(255);
                    }
                    update({width, height}, {x, y, w, h}, std::move(data));
                    pixels = true;
                    continue;
                }
                for (int i = 0; i < w * h; i++)
                    for (int c = 0; c < 3; c++)
                        rgb[((y + i / w) * width + x + i % w) * 3 + c] = data[i * 4 + 2 - c];
                pixels |= w * h > 0;
            }
            if (update)
                return pixels ? "ok" : QByteArray{};
            if (pixels)
                return "P6\n" + QByteArray::number(width) + " " + QByteArray::number(height) +
                       "\n255\n" + rgb;
        }
    }
};
void selectTablet(const QJsonObject &r, int head) {
    // Rootstock 11 accepts the QMP head yet delivers every event to
    // the current mouse. The tablets register in command-line order.
    QList<int> tablets;
    for (auto m : qmp(r, "query-mice").toArray()) {
        auto mouse = m.toObject();
        if (mouse["absolute"].toBool() && mouse["name"] == "QEMU HID Tablet")
            tablets << mouse["index"].toInt();
    }
    std::sort(tablets.begin(), tablets.end());
    if (tablets.size() != r["heads"].toInt())
        throw Error{"tablet_unavailable"};

    if (!qmp(r, "human-monitor-command",
             {{"command-line", "mouse_set " + QString::number(tablets[head])}})
             .toString()
             .trimmed()
             .isEmpty())
        throw Error{"tablet_unavailable"};
}
void hold(int ms, const Cancel &cancel) {
    QDeadlineTimer timer(ms);
    while (!timer.hasExpired() && !cancel())
        QThread::msleep(5);
}
} // namespace
// RFB button masks are per client. A new viewer sending a zero mask
// does not necessarily release a previous viewer's tablet press. On
// Rootstock JP24 the QMP release reaches TouchBridge as BTN_TOUCH up.
Writer::Writer(const QJsonObject &run)
    : lock(run["directory"].toString() + "/input.lock"),
      pending(run["runtime"].toString() + "/pointer.down") {
    lock.setStaleLockTime(0);
    if (!lock.tryLock())
        throw Error{"input_busy"};
    if (!run.contains("legacy") && QFile::exists(pending)) {
        QJsonObject button{{"button", "left"}, {"down", false}};
        QJsonObject event{{"type", "btn"}, {"data", button}};
        qmp(run, "input-send-event", {{"events", QJsonArray{event}}});
        QFile::remove(pending);
    }
    if (run["heads"].toInt() > 1)
        selectTablet(run, 0);
}

void capture(const QJsonObject &r, QString path, int head) {
    bool stream = r.contains("legacy") || r["display"] == "egl-vnc";
    if (head < 0 || head >= r["heads"].toInt() || (stream && head))
        throw Error{"invalid_head"};
    if (stream) {
        Rfb client(r);
        auto data = client.frame();
        QSaveFile f(path);
        if (!f.open(QFile::WriteOnly) || f.write(data) != data.size() || !f.commit())
            throw Error{"capture_failed"};
    } else {
        QJsonObject a{{"filename", path}};
        if (r["heads"].toInt() > 1) {
            a["device"] = "qengine-gpu";
            a["head"] = head;
        }
        qmp(r, "screendump", a);
    }
}
void tap(const QJsonObject &r, int x, int y, int ms, const Cancel &cancel, int head) {
    const bool multi = r["heads"].toInt() > 1;
    if (head < 0 || head >= r["heads"].toInt() || (head && r["display"] == "egl-vnc"))
        throw Error{"invalid_head"};
    Writer writer(r);
    if (multi && r["display"] == "vnc") {
        // VNC is wired to Deck 1. Ask the selected scanout for its actual
        // size before targeting its dedicated absolute tablet over QMP.
        QTemporaryFile frame(r["runtime"].toString() + "/head-XXXXXX");
        if (!frame.open())
            throw Error{"capture_failed"};
        capture(r, frame.fileName(), head);
        frame.seek(0);
        if (frame.readLine().trimmed() != "P6")
            throw Error{"inactive_head"};
        auto size = frame.readLine().simplified().split(' ');
        int w = size.value(0).toInt(), h = size.value(1).toInt();
        if (w < 2 || h < 2)
            throw Error{"inactive_head"};
        if (x < 0 || y < 0 || x >= w || y >= h)
            throw Error{"invalid_point"};
        auto abs = [](QString axis, int n, int max) {
            return QJsonObject{
                {"type", "abs"},
                {"data", QJsonObject{{"axis", axis}, {"value", int(qint64(n) * 32767 / (max - 1))}}}};
        };
        auto pointer = [&](bool down) {
            QJsonObject btn{{"type", "btn"}, {"data", QJsonObject{{"button", "left"}, {"down", down}}}};
            qmp(r, "input-send-event",
                {{"device", "qengine-gpu"},
                 {"head", head},
                 {"events", QJsonArray{abs("x", x, w), abs("y", y, h), btn}}});
        };
        if (cancel())
            throw Error{"interrupted"};
        if (!QFile(writer.pending).open(QIODevice::WriteOnly))
            throw Error{"cannot_record_press"};
        selectTablet(r, head);
        pointer(true);
        hold(ms, cancel);
        pointer(false);
        selectTablet(r, 0);
        QFile::remove(writer.pending);
        if (cancel())
            throw Error{"interrupted"};
        return;
    }
    Rfb client(r);
    if (x < 0 || y < 0 || x >= client.width || y >= client.height)
        throw Error{"invalid_point"};
    if (r.contains("legacy"))
        client.frame();
    // Resynchronize after a writer died with the button down.
    client.pointer(x, y, false);
    if (cancel())
        throw Error{"interrupted"};
    if (!r.contains("legacy") && !QFile(writer.pending).open(QIODevice::WriteOnly))
        throw Error{"cannot_record_press"};
    client.pointer(x, y, true);
    hold(ms, cancel);
    client.pointer(x, y, false);
    QFile::remove(writer.pending);
    if (cancel())
        throw Error{"interrupted"};
}

// Resolve the same deck template and per-instance patches used by the panel.
QJsonObject press(const QJsonObject &r, QString name, int ms, const Cancel &cancel) {
    LayoutCatalog catalog(QDir(r["directory"].toString()).absoluteFilePath("../../../layouts"));
    auto product = r["product"].toString();
    if (!r.contains("midi") || !catalog.names.contains(product))
        throw Error{"no_panel"};
    const auto &layout = catalog.panels[catalog.names[product]];
    const bool akai = layout.ccLamps;
    const auto *control = layout.findElement(name.toStdString());
    if (!control)
        throw Error{"invalid_control"};
    auto midiSpec = control->p["midi"].toObject();
    int ch = midiSpec["ch"].toInt(layout.midiChannel), note = midiSpec["note"].toInt(-1);
    if (ch < 0 || ch > 15 || note < 0 || note > 127)
        throw Error{"invalid_control"};
    Writer writer(r);
    QTcpSocket midi;
    midi.connectToHost(QHostAddress::LocalHost, r["midi"].toInt());
    if (!midi.waitForConnected(1000))
        throw Error{"midi_unavailable"};
    // Discard replay before counting feedback from this press.
    QByteArray replay;
    QDeadlineTimer drain(akai ? 750 : 350);
    while (!drain.hasExpired() && midi.waitForReadyRead(drain.remainingTime()))
        replay += midi.readAll();
    replay += midi.readAll();
    auto button = [&](bool down) {
        QByteArray b;
        b += char((down ? 0x90 : 0x80) | ch);
        b += char(note);
        b += char(down ? 127 : 0);
        send(midi, b);
    };
    if (cancel())
        throw Error{"interrupted"};
    button(true);
    hold(ms, cancel);
    button(false);
    if (cancel())
        throw Error{"interrupted"};
    QJsonObject result{{"control", name}, {"released", true}};
    if (akai) {
        QJsonObject buttons, pads;
        // mpcsurface forwards complete lamp messages. TCP may split one
        // across reads, so decode only after collecting the replay.
        for (int i = 0; i < replay.size();) {
            auto byte = [&](int n) { return int(quint8(replay[i + n])); };
            int status = byte(0);
            if (status == 0xf0) {
                auto end = replay.indexOf(char(0xf7), i);
                if (end < 0)
                    break;
                if (end - i == 11 && byte(1) == 0x47 && byte(4) == 0x65 && byte(5) == 0 && byte(6) == 4)
                    pads[QString::number(byte(7))] = QJsonArray{byte(8), byte(9), byte(10)};
                i = end + 1;
            } else if (i + 2 < replay.size() && (status & 0xf0) == 0xb0) {
                buttons[QString::number((status & 15) * 128 + byte(1))] = byte(2) == 0   ? "off"
                                                                          : byte(2) == 1 ? "dim"
                                                                                         : "lit";
                i += 3;
            } else
                ++i;
        }
        result["lamp_replay"] = !buttons.isEmpty() || !pads.isEmpty();
        result["buttons"] = buttons;
        result["pads"] = pads;
        return result;
    }
    result["lamp_replay"] = replay.contains(QByteArray::fromHex("f000020b7f14030005"));
    if (name.endsWith(".play")) {
        QByteArray prefix = QByteArray::fromHex("f000020b7f14030005");
        prefix += char(ch);
        prefix += char(note);
        QByteArray data;
        bool bright = false;
        QDeadlineTimer timer(2000);
        while (!timer.hasExpired() && !cancel()) {
            if (!midi.waitForReadyRead(qMin<qint64>(100, timer.remainingTime())))
                continue;
            data += midi.readAll();
            int end;
            while ((end = data.indexOf(char(0xf7))) >= 0) {
                auto msg = data.left(end + 1).right(15);
                data.remove(0, end + 1);
                if (msg.size() != 15 || !msg.startsWith(prefix))
                    continue;
                auto rgb = msg.mid(11, 3);
                if (rgb == QByteArray(3, 0))
                    continue;
                if (timer.remainingTime() > 1000)
                    bright = rgb == QByteArray::fromHex("00117f");
                else if (rgb != QByteArray::fromHex("00117f"))
                    bright = false;
            }
            data = data.right(14);
        }
        if (cancel())
            throw Error{"interrupted"};
        result["play_lamp"] = bright;
    }
    return result;
}
} // namespace QEngine

void RfbClient::start(QJsonObject run, std::function<void()> frame, std::function<void(QString)> error) {
    disconnect();
    stopping = false;
    updates = 0;
    thread.reset(QThread::create([this, run, frame, error] {
        using namespace QEngine;
        try {
            Rfb client(run, true);
            // The worker owns all socket I/O. Wait for either an RFB byte or
            // queued input, even if an incremental request never gets a reply.
            QEventLoop loop;
            QTimer timeout;
            timeout.setSingleShot(true);
            timeout.setTimerType(Qt::PreciseTimer);
            QObject::connect(&client.s, &QTcpSocket::readyRead, &loop, &QEventLoop::quit);
            QObject::connect(&client.s, &QTcpSocket::disconnected, &loop, &QEventLoop::quit);
            QObject::connect(&timeout, &QTimer::timeout, &loop, &QEventLoop::quit);
            {
                std::lock_guard guard(mutex);
                reader = client.reader = &loop;
            }
            auto clear = qScopeGuard([&] {
                std::lock_guard guard(mutex);
                reader = nullptr;
            });
            client.pump = [&] {
                std::lock_guard guard(mutex);
                for (auto e : queue)
                    client.pointer(e.x, e.y, e.down);
                queue.clear();
                sent.notify_all();
                if (stopping)
                    throw Error{"closed"};
            };
            auto apply = [&](QSize sz, QRect area, const QByteArray &data) {
                std::lock_guard guard(mutex);
                if (size != sz) {
                    size = sz;
                    pixels = QByteArray(size.width() * size.height() * 4, 0);
                    dirty = QRect({}, size);
                }
                for (int i = 0; i < area.height(); i++)
                    memcpy(pixels.data() + 4 * ((area.y() + i) * size.width() + area.x()),
                           data.constData() + 4 * i * area.width(), 4 * area.width());
                dirty |= area;
            };
            bool incremental = false;
            for (;;) {
                // An idle screen may have no updates indefinitely. Keep pumping
                // pointer events while waiting for the next rectangle.
                client.deadline = QDeadlineTimer(incremental ? -1 : 10000);
                if (!incremental)
                    timeout.start(10000);
                incremental = !client.frame(apply, incremental).isEmpty();
                timeout.stop();
                if (incremental) {
                    ++updates;
                    frame();
                }
            }
        } catch (const Error &e) {
            if (!stopping)
                error(e.message);
        }
    }));
    thread->start();
}
void RfbClient::disconnect() {
    if (!thread)
        return;
    releasePointer();
    {
        std::lock_guard guard(mutex);
        stopping = true;
        wakeReader();
    }
    thread->wait();
    thread.reset();
    std::lock_guard guard(mutex);
    updates = 0;
    pixels.clear();
    size = {};
    dirty = {};
    queue.clear();
    last = {};
}
bool RfbClient::takeDirty(DirtyRegion &out, bool full) {
    std::lock_guard guard(mutex);
    auto area = full ? QRect({}, size) : dirty;
    if (area.isEmpty())
        return false;
    out = {size.width(), size.height(), area.x(), area.y(), area.width(), area.height(), {}};
    out.pixels.resize(out.w * out.h * 4);
    for (int i = 0; i < out.h; i++)
        memcpy(out.pixels.data() + 4 * i * out.w,
               pixels.constData() + 4 * ((out.y + i) * out.fbWidth + out.x), 4 * out.w);
    dirty = {};
    return true;
}
void RfbClient::wakeReader() {
    // Queuing also covers input arriving between pump() and exec().
    if (reader)
        QMetaObject::invokeMethod(reader, &QEventLoop::quit, Qt::QueuedConnection);
}
std::pair<int, int> RfbClient::sendPointer(double u, double v, bool down) {
    std::lock_guard guard(mutex);
    if (size.isEmpty())
        return {-1, -1};
    if (queue.empty())
        wakeReader();
    last = {qBound(0, int(u * size.width()), size.width() - 1),
            qBound(0, int(v * size.height()), size.height() - 1), down};
    if (!queue.empty() && queue.last().down == down)
        queue.last() = last;
    else
        queue.append(last);
    return {last.x, last.y};
}
void RfbClient::releasePointer() {
    std::lock_guard guard(mutex);
    if (last.down) {
        wakeReader();
        last.down = false;
        queue.append(last);
    }
}
bool RfbClient::flushPointer() {
    std::unique_lock guard(mutex);
    return sent.wait_for(guard, std::chrono::milliseconds(500), [&] { return queue.empty(); });
}
