#include "DeviceController.hpp"
#include "launch.h"
#include <QColor>
#include <QtConcurrent>
#include <sys/file.h>
using namespace QEngine;
#ifdef Q_OS_MACOS
void detentHaptic();
#endif
DeviceController::DeviceController(QString root) : host{root}, catalog(root + "/layouts") {
    auto probe = new QFutureWatcher<QVariantMap>(this);
    connect(probe, &QFutureWatcher<QVariantMap>::finished, this, [this, probe] {
        accelerators = probe->result();
        emit acceleratorsChanged();
        probe->deleteLater();
    });
    probe->setFuture(QtConcurrent::run([root] {
        return QVariantMap{{"armhf", availableAccelerators(root, true)},
                           {"arm64", availableAccelerators(root, false)}};
    }));
    connect(&serial, &QLocalSocket::readyRead, this, [this] {
        // Engine OS queries the cursor position to size the login terminal.
        // A query can span reads. The log already contains the output.
        serialTail += serial.readAll();
        if (serialTail.contains("\x1b[6n"))
            serial.write("\x1b[24;80R");
        serialTail = serialTail.right(3);
    });
    connect(&serial, &QLocalSocket::disconnected, this, [this] { serialLock.close(); });
    products = host.products().toVariantList();
    layouts = catalog.panels.keys();
    loadPanel({});
    connect(&midi, &QTcpSocket::readyRead, this, &DeviceController::receive);
    connect(&midi, &QTcpSocket::connected, this, &DeviceController::changed);
    connect(&midi, &QTcpSocket::disconnected, this, [this] {
        if (writer)
            fail("MIDI disconnected");
    });
    connect(&midi, &QTcpSocket::errorOccurred, this, [this] {
        if (writer)
            fail(midi.errorString());
    });
    connect(&action, &QFutureWatcher<QString>::finished, this, [this] {
        busy = false;
        message = action.result();
        if (message.isEmpty()) {
            if (!buildName.isEmpty())
                select(buildName);
            else if (!removing.isEmpty() && selected == removing)
                select({});
        }
        removing.clear();
        buildName.clear();
        cancelling = false;
        emit changed();
        refresh();
    });
    connect(&poll, &QTimer::timeout, this, [this] {
        if (!busy)
            refresh();
        emit statsChanged();
    });
    connect(&scan, &QFutureWatcher<Snapshot>::finished, this, &DeviceController::applySnapshot);
    poll.start(1500);
    refresh();
}
DeviceController::~DeviceController() {
    detach();
    cancelRequested = true;
    action.waitForFinished();
}
void DeviceController::refresh() {
    if (scanning || busy)
        return;
    scanning = true;
    scan.setFuture(QtConcurrent::run([host = host, epoch = generation] {
        Snapshot snapshot{{}, {}, {}, epoch};
        try {
            snapshot.runs = host.runs();
            snapshot.list = host.list();
        } catch (const Error &e) {
            snapshot.error = e.message;
        }
        return snapshot;
    }));
}
void DeviceController::applySnapshot() {
    scanning = false;
    const auto snapshot = scan.result();
    if (snapshot.epoch != generation || busy) {
        refresh();
        return;
    }
    if (!snapshot.error.isEmpty()) {
        message = snapshot.error;
    } else {
        const auto &runs = snapshot.runs;
        const auto &list = snapshot.list;
        QSet<QString> active;
        for (auto run : runs)
            active.insert(run.toObject()["id"].toString());
        positions.removeIf([&](auto it) { return !active.contains(it.key()); });
        QVariantList rows;
        QJsonObject next;
        for (auto v : list) {
            auto row = v.toObject();
            auto name = row["instance"].toString();
            if (selected.isEmpty() && preview.isEmpty())
                selected = name;
            if (name == selected)
                loadPanel(catalog.names.value(row["product"].toString()));
            row["running"] = false;
            for (auto item : runs) {
                auto r = item.toObject();
                if (r["instance"] != name)
                    continue;
                row["running"] = true;
                row["session"] = r;
                if (selected == name)
                    next = r;
            }
            rows.append(row.toVariantMap());
        }
        instances = rows;
        if (next.value("id").toString() != current.value("id").toString())
            bind(next);
    }
    emit changed();
}
void DeviceController::select(QString name) {
    if (busy)
        return;
    detach();
    preview.clear();
    selected = name;
    message.clear();
    QVariantMap row;
    for (const auto &entry : instances)
        if (entry.toMap()["instance"] == name)
            row = entry.toMap();
    loadPanel(catalog.names.value(row["product"].toString()));
    if (row.contains("session"))
        bind(QJsonObject::fromVariantMap(row["session"].toMap()));
    emit changed();
    refresh();
}
void DeviceController::detach() {
    ++generation;
    control(false);
    viewer.disconnect();
    current = {};
    connected = false;
    emit instanceChanged();
    emit screenStateChanged();
}
void DeviceController::bind(QJsonObject run) {
    detach();
    if (!run.contains("id"))
        return;
    current = run;
    emit instanceChanged();
    // A queued frame or failure can arrive after the old worker has
    // joined. It must never enable input or drop the next guest's lock.
    auto epoch = generation;
    viewer.start(
        run,
        [this, epoch] {
            QMetaObject::invokeMethod(
                this,
                [this, epoch] {
                    if (epoch != generation)
                        return;
                    if (!connected) {
                        connected = true;
                        if (autoControl)
                            control(true);
                        emit screenStateChanged();
                        emit changed();
                    }
                    emit screenFrameDirty();
                },
                Qt::QueuedConnection);
        },
        [this, epoch](QString error) {
            QMetaObject::invokeMethod(
                this,
                [this, epoch, error] {
                    if (epoch != generation)
                        return;
                    control(false);
                    connected = false;
                    message = error;
                    emit screenStateChanged();
                    emit changed();
                },
                Qt::QueuedConnection);
        });
}
void DeviceController::power(bool restart) {
    if (busy || selected.isEmpty())
        return;
    auto old = current;
    busy = true;
    message.clear();
    detach();
    emit changed();
    action.setFuture(QtConcurrent::run([host = host, name = selected, old, restart, sound = hostAudio,
                                        gl = useGl, accel = accelerator]() -> QString {
        try {
            if (old.contains("id"))
                host.stop(old["id"].toString());
            if (!old.contains("id") || restart) {
                Launch opts;
                opts.instance = name;
                opts.accelerator = accel;
                opts.display = gl ? "egl-vnc" : "vnc";
                opts.hostAudio = sound;
                opts.record = old["record"].toBool();
                opts.snapshot = old["snapshot"].toBool(true);
                host.start(opts);
            }
            return {};
        } catch (const Error &e) {
            return e.message;
        }
    }));
}
void DeviceController::fail(QString error) {
    control(false);
    message = error;
    emit changed();
}
void DeviceController::control(bool take) {
    if (!take) {
        closeConsole();
        release(true);
        auto lock = std::move(writer);
        if (lock)
            viewer.flushPointer();
        touch.disconnectFromServer();
        touch.abort();
        midi.disconnectFromHost();
        if (midi.state() != QTcpSocket::UnconnectedState)
            midi.waitForDisconnected(500);
        midi.abort();
        pending.clear();
        splitChannels.clear();
        brightPlay.clear();
        log.clear();
        play.invalidate();
        latency = -1;
    } else if (!writer && connected) {
        try {
            message.clear();
            host.status(current.value("id").toString());
            writer = std::make_unique<Writer>(current);
            if (current.contains("touch"))
                touch.connectToServer(current["touch"].toString());
            if (usesPanel())
                midi.connectToHost(QHostAddress::LocalHost, current["midi"].toInt());
        } catch (const Error &e) {
            message = e.message == "input_busy"
                          ? "Viewing only. Another client has control of this guest."
                          : e.message;
        }
    }
    emit changed();
}
void DeviceController::release(bool includeLocks) {
    emit releaseInputsRequested(includeLocks);
    const auto notes = held.keys();
    for (const auto &id : notes) {
        // A latched FX paddle survives focus changes. Release the note
        // before giving up the writer or attaching to another guest.
        auto element = layout.findElement(id.toStdString());
        if (!includeLocks && element && element->p["lock"].toBool())
            continue;
        releaseNote(id);
    }
    viewer.releasePointer();
}
void DeviceController::contact(int slot, double u, double v, bool down) {
    if (!writer || touch.state() != QLocalSocket::ConnectedState)
        return;
    auto axis = [down](double v) { return down ? qRound(qBound(0., v, 1.) * 65535) : -1; };
    auto line = QByteArray::number(slot) + ' ' + QByteArray::number(axis(u)) + ' ' +
                QByteArray::number(axis(v)) + '\n';
    if (touch.bytesToWrite() > 65536 || touch.write(line) != line.size())
        touch.abort();
    else
        touch.flush();
}
bool DeviceController::pointer(bool down) {
    if (!writer)
        return false;
    if (current.contains("legacy"))
        return true;
    if (down && !QFile(writer->pending).open(QIODevice::WriteOnly)) {
        fail("cannot_record_press");
        return false;
    }
    if (!down && viewer.flushPointer())
        QFile::remove(writer->pending);
    return true;
}
void DeviceController::send(int status, int key, int value) {
    if (!writer || midi.state() != QTcpSocket::ConnectedState || key < 0 || key > 127)
        return;
    QByteArray data;
    data += char(status);
    data += char(key);
    data += char(value);
    // QTcpSocket queues the unwritten suffix until the socket becomes writable.
    if (midi.bytesToWrite() > 65536 || midi.write(data) != data.size()) {
        fail("MIDI write failed");
        return;
    }
    log.prepend("> " + data.toHex(' '));
    if (log.size() > 10)
        log.removeLast();
}
void DeviceController::pressNote(QString id, int ch, int key) {
    if (!writing() || ch < 0 || ch > 15 || key < 0 || key > 127)
        return;
    const auto previous = held.value(id, {-1, -1});
    if (previous == qMakePair(ch, key))
        return;
    held.insert(id, {ch, key});
    send(0x90 | ch, key, 127);
    if (previous.first >= 0)
        send(0x80 | previous.first, previous.second, 0);
}
void DeviceController::releaseNote(QString id) {
    // The guest may have switched pad modes since the press.
    if (!held.contains(id))
        return;
    const auto [ch, key] = held.take(id);
    send(0x80 | ch, key, 0);
}
void DeviceController::touchEncoder(QString id, bool down) {
    auto token = "touch:" + id;
    if (!down)
        return releaseNote(token);
    auto e = layout.findElement(id.toStdString());
    if (!e)
        return;
    auto m = e->p["midi"].toObject();
    pressNote(token, m["ch"].toInt(layout.midiChannel), m["touch"].toInt(-1));
}
void DeviceController::pad(QString id, int quarter, double x, double y) {
    if (!writing() || quarter < 0 || quarter > 3)
        return;
    auto e = layout.findElement(id.toStdString());
    if (!e || !e->p["quadrants"].toBool())
        return;
    auto m = e->p["midi"].toObject();
    const bool mpc = m.contains("pad");
    const int ch = mpc ? 10 : m["lamp_ch"].toInt(-1);
    if (splitChannels.contains(ch)) {
        auto zones = m[mpc ? "pad" : "lamp"].toArray();
        pressNote(id, ch, zones.at(mpc ? quarter ^ 2 : quarter).toInt(-1));
        return;
    }
    if (m.contains("xy")) {
        const int cc = m["xy"].toInt();
        send(0xb0 | ch, cc, qRound(qBound(0., x, 1.) * 127));
        send(0xb0 | ch, cc + 1, qRound(qBound(0., y, 1.) * 127));
    }
    pressNote(id, m["ch"].toInt(layout.midiChannel), m["note"].toInt(-1));
}
void DeviceController::note(QString id, bool down) {
    if (!down)
        return releaseNote(id);
    if (!writing() || held.contains(id))
        return;
    auto e = layout.findElement(id.toStdString());
    if (!e)
        return;
    auto m = e->p["midi"].toObject();
    int key = m["note"].toInt(-1), ch = m["ch"].toInt(layout.midiChannel);
    if (id.endsWith(".play")) {
        latency = -1;
        // A press while already bright can pause the deck. The next
        // bright phase of its paused blink is not Play feedback.
        if (brightPlay.value(ch * 128 + key, true))
            play.invalidate();
        else
            play.start();
        playNote = key;
        playChannel = ch;
    }
    pressNote(id, ch, key);
}
double DeviceController::position(QString id, double fallback) const {
    return positions.value(current["id"].toString()).value(id, fallback);
}
void DeviceController::move(QString id, double value) {
    if (!writing())
        return;
    auto e = layout.findElement(id.toStdString());
    if (!e)
        return;
    auto m = e->p["midi"].toObject();
    int status = 0xb0 | m["ch"].toInt(layout.midiChannel);
    auto cc = m["cc"];
    if (e->kind == "switch" && m.contains("note")) {
        auto values = m["values"].toArray();
        note(id, values.isEmpty() ? value >= .5
                                  : values.at(qRound(value * (values.size() - 1))).toInt() > 0);
        return;
    }
    if (e->kind == "encoder" || m["relative"].toBool()) {
        int address = e->relativeCc();
        if (address < 0 || address > 127)
            return;
        for (int i = 0; i < qMin(64, qAbs(qRound(value))); i++)
            send(status, address, value > 0 ? 1 : 127);
        return;
    }
    int v = e->kind == "jog" ? int(floor(value * m["ticks"].toDouble(1024))) & 16383
                             : qRound(qBound(0., value, 1.) * 16383);
    if (m["invert"].toBool())
        v = 16383 - v;
    auto pair = cc.toArray();
    // Engine keeps the mixer running while the panel is detached. Restore
    // the displayed controls on return without sending a new gain or fade.
    if ((e->kind == "fader" || e->kind == "knob") && (pair.size() == 2 || cc.isDouble()))
        positions[current["id"].toString()][id] = value;
    if (pair.size() == 2) {
        send(status, pair[0].toInt(), v >> 7);
        send(status, pair[1].toInt(), v & 127);
    } else if (cc.isDouble()) {
        auto values = m["values"].toArray();
        send(status, cc.toInt(),
             values.empty() ? v >> 7 : values.at(qRound(v * (values.size() - 1) / 16383.)).toInt());
    }
}
void DeviceController::receive() {
    pending += midi.readAll();
    while (!pending.isEmpty()) {
        int status = quint8(pending[0]);
        int len = status == 0xf0 ? pending.indexOf(char(0xf7)) + 1 : 3;
        if (!len || len > pending.size()) {
            if (pending.size() > 8192)
                fail("Invalid MIDI");
            return;
        }
        auto b = pending.left(len);
        pending.remove(0, len);
        int ch = status & 15, note = -1;
        QString color;
        bool lit = false;
        // The hardware switches between one note per pad and one per
        // quarter. JP24 selects it independently for the two decks.
        if (len == 22 && b.startsWith(QByteArray::fromHex("f000020b7f146c000c000000")) &&
            quint8(b[12]) < 2) {
            int channel = 8 + b[12];
            if (b[20] == 1)
                splitChannels.insert(channel);
            else
                splitChannels.remove(channel);
            continue;
        }
        if (len == 20 && b[0] == char(0xf0) && b[1] == 0x47 && b[4] == 0x6c &&
            ((b[3] == 0x58 && b[8] == 0x14) || (b[3] == 0x5a && b[8] == 0x0f))) {
            if (b[18] == 2)
                splitChannels.insert(10);
            else
                splitChannels.remove(10);
            continue;
        }
        if (len == 12 && b[1] == 0x47 && b[4] == 0x65 && b[5] == 0 && b[6] == 4) {
            // Akai addresses each pad quadrant independently of the note channel.
            auto level = [](quint8 v) { return pow(v / 127., 1. / 2.2); };
            auto c = QColor::fromRgbF(level(b[8]), level(b[9]), level(b[10]));
            emit lamp(16, b[7], c.name(), c.value() > 0);
            continue;
        } else if (len == 15 && b.startsWith(QByteArray::fromHex("f000020b7f")) &&
                   b.mid(6, 3) == QByteArray::fromHex("030005")) {
            ch = b[9];
            note = b[10];
            // JP24 encodes hue with gamma 3.5. Use display gamma for
            // brightness so an unused pad (6,6,6) stays dim.
            const double drive = std::max({b[11], b[12], b[13]}) / 127.;
            const double dim = pow(drive, 1. / 2.2 - 1. / 3.5);
            auto level = [dim](quint8 v) { return pow(v / 127., 1. / 3.5) * dim; };
            auto c = QColor::fromRgbF(level(b[11]), level(b[12]), level(b[13]));
            color = c.name();
            lit = c.value() > 0;
        } else if ((status & 0xe0) == 0x80 && len == 3) {
            note = b[1];
            lit = status >= 0x90 && b[2];
        }
        if ((status & 0xf0) == 0xb0 && len == 3) {
            emit level(ch, b[1], b[2]);
            if (layout.ccLamps)
                emit lamp(ch, b[1], {}, b[2] > 1);
        }
        if (note < 0)
            continue;
        // JP24 also sends note echoes and repeats the current RGB state.
        // Only time a transition from a known dim lamp to steady Play blue.
        if (current["product"] == "JP24" && !color.isEmpty() && b[5] == 0x14) {
            int address = ch * 128 + note;
            bool bright = b.mid(11, 3) == QByteArray::fromHex("00117f");
            if (play.isValid() && ch == playChannel && note == playNote) {
                if (play.elapsed() > 1000)
                    play.invalidate();
                else if (bright && !brightPlay.value(address, true)) {
                    latency = play.elapsed();
                    play.invalidate();
                }
            }
            brightPlay[address] = bright;
        }
        emit lamp(ch, note, color, lit);
        log.prepend("< " + b.toHex(' '));
        if (log.size() > 10)
            log.removeLast();
    }
}
QString DeviceController::diagnostics() const {
    return QString("VNC updates %1\nMIDI Play lamp %2\n%3")
        .arg(viewer.updates.load())
        .arg(latency < 0 ? "unavailable" : QString::number(latency) + " ms", log.join('\n'));
}
void DeviceController::pulse() {
#ifdef Q_OS_MACOS
    if (haptics)
        detentHaptic();
#endif
}
void DeviceController::closeConsole() {
    serial.abort();
    serialLock.close();
    serialTail.clear();
}

QString DeviceController::sendConsoleLine(QString line) {
    if (!writing())
        return "Take control to type in the console";
    if (!serialLock.isOpen()) {
        // Share serial.py's flock. QEMU queues a second client and could
        // otherwise deliver stale input after the first client disconnects.
        auto path = current["runtime"].toString() + "/serial";
        serialLock.setFileName(path + ".lock");
        if (!serialLock.open(QFile::Append) || flock(serialLock.handle(), LOCK_EX | LOCK_NB)) {
            serialLock.close();
            return "Serial console busy or unavailable";
        }
        serial.connectToServer(path);
        if (!serial.waitForConnected(500)) {
            closeConsole();
            return "Cannot connect to serial console";
        }
    }
    auto data = line.toUtf8() + '\r';
    if (serial.bytesToWrite() > 65536 || serial.write(data) != data.size()) {
        closeConsole();
        return "Cannot send console input";
    }
    serial.flush();
    return {};
}

QString DeviceController::console() const {
    QFile f(current["runtime"].toString() + "/console.log");
    if (!f.open(QIODevice::ReadOnly))
        return {};
    f.seek(qMax<qint64>(0, f.size() - 16384));
    static const QRegularExpression escape(R"(\x1b(?:\[[0-?]*[ -/]*[@-~]|.))");
    return QString::fromUtf8(f.readAll()).remove(escape).remove('\r');
}

void DeviceController::media(QUrl file) {
    if (!writing())
        return;
    try {
        if (file.isEmpty()) {
            qmp(current, "device_del", {{"id", "desktop-usb"}});
            message = "USB removed";
        } else {
            auto path = file.toLocalFile();
            if (!QFileInfo(path).isFile())
                throw Error{"Choose a raw disk image"};
            // Never give a guest write access to the user's source image.
            try {
                qmp(current, "blockdev-del", {{"node-name", "desktop-drive"}});
            } catch (const Error &) {
            }
            qmp(current, "blockdev-add",
                {{"node-name", "desktop-drive"},
                 {"driver", "raw"},
                 {"read-only", true},
                 {"file", QJsonObject{{"driver", "file"}, {"filename", path}}}});
            qmp(current, "device_add",
                {{"driver", "usb-storage"},
                 {"drive", "desktop-drive"},
                 {"id", "desktop-usb"},
                 {"bus", "xhci.0"}});
            message = "USB attached read-only";
        }
    } catch (const Error &e) {
        message = e.message;
    }
    emit changed();
}

void DeviceController::loadPanel(QString name) {
    if (panel.contains("name") && panel["name"] == name)
        return;
    layout = catalog.panels.value(name);
    const auto &source = layout;
    mapped = false;
    panel.clear();
    panel["name"] = name;
    panel["labelSize"] = source.labelSize;
    panel["textScale"] = source.textScale;
    panel["lcd"] = QVariantList{0, 0, 100, 100};
    QVariantList art, controls;
    bool frontControls = false;
    for (auto &face : source.faces)
        if (!face.body["none"].toBool()) {
            auto body = face.body.toVariantMap();
            body["kind"] = "panel";
            body["rect"] = QVariantList{face.rect.x, face.rect.y, face.rect.z, face.rect.w};
            art.append(body);
        }
    for (const auto &e : source.elements) {
        auto map = e.p.toVariantMap();
        map["id"] = QString::fromStdString(e.id);
        if (e.kind == "lcd")
            panel["lcd"] = map["rect"];
        else if (e.kind == "button" || e.kind == "pad" || e.kind == "knob" || e.kind == "encoder" ||
                 e.kind == "jog" || e.kind == "meter" || e.kind == "fader" || e.kind == "switch" ||
                 e.kind == "led" || e.kind == "footswitch") {
            if (e.face != 0 && e.kind != "led" && e.kind != "meter")
                frontControls = true;
            mapped |= e.p.contains("midi");
            controls.append(map);
        } else
            art.append(map);
    }
    panel["art"] = art;
    panel["controls"] = controls;
    panel["width"] = source.size.x;
    panel["height"] = source.size.y;
    if (source.faces.size() > 1 && !frontControls) {
        const auto &top = source.faces.front().rect;
        panel["topSize"] = QSizeF(top.z, top.w);
    }
    panel["channel"] = source.midiChannel;
    auto bezel = source.bezel.toVariantMap();
    if (!bezel.contains("bands")) {
        auto body = source.faces.empty() ? QJsonObject{} : source.faces.front().body;
        bezel["bands"] = QVariantList{QVariant(QVariantList{body["color"].toString("#25282e"), 1})};
        bezel["edge"] = body["edge"].toString("#34363d");
    }
    panel["bezel"] = bezel;
    emit panelChanged();
}
