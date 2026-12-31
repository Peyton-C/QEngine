#include "launch.h"
#include <QLocalSocket>
#include <QTcpServer>
#include <QTcpSocket>
#include <QtCore>
#include <algorithm>
#include <array>
#include <csignal>
#include <fcntl.h>
#include <sys/wait.h>
#include <thread>
#include <unistd.h>

namespace QEngine {
namespace {
QString read(QString path) {
    QFile f(path);
    if (!f.open(QFile::ReadOnly))
        throw Error{"cannot read " + path};
    return QString::fromUtf8(f.readAll());
}
} // namespace
QMap<QString, QString> fields(QString path) {
    QMap<QString, QString> values;
    for (auto line : read(path).split('\n')) {
        line = line.trimmed();
        auto i = line.indexOf('=');
        if (i <= 0 || line.startsWith('#'))
            continue;
        QString v = line.mid(i + 1).trimmed();
        if (v.size() >= 2 && (v.front() == '\'' || v.front() == '"') && v.back() == v.front())
            v = v.mid(1, v.size() - 2);
        else
            v.replace(QRegularExpression(R"(\\(.))"), "\\1"); // Bash printf %q in instance.env
        QString key = line.left(i).trimmed();
        bool exported = key.startsWith("export ");
        if (exported)
            key = key.mid(7).trimmed();
        static const QSet<QString> recorded = {
            "ARCH",       "DEVICE",          "FIRMWARE_IMG", "PRODUCT_CODE",    "DISPLAY_MODE",
            "LAUNCHER",   "ROOTFS_IMG",      "DATA_IMG",     "SD_IMG",          "KERNEL_IMG",
            "INITRD_IMG", "SSH_PORT",        "VNC_DISPLAY",  "ENGINE_VNC_PORT", "MIDI_PORT",
            "SMP",        "GPU_MAX_OUTPUTS", "SCREEN",       "MONTERO",         "AUDIO_CARD_NAME"};
        if (recorded.contains(key) || (exported && !key.startsWith("QENGINE_")))
            values.insert(key, v);
    }
    return values;
}
namespace {
QString dir(QString root, QString id) {
    if (QUuid(id).isNull() || QUuid(id).toString(QUuid::WithoutBraces) != id)
        throw Error{"invalid_run"};
    return root + "/build/runs/" + id;
}
QJsonObject record(QString root, QString id) {
    auto r = QJsonDocument::fromJson(read(dir(root, id) + "/run.json").toUtf8()).object();
    if (r["id"] != id)
        throw Error{"invalid_record"};
    return r;
}
} // namespace

QJsonObject Host::inspect(QString name) const {
    if (name.isEmpty() || name.contains('/') || name == "." || name == "..")
        throw Error{"invalid_instance"};
    auto v = fields(root + "/build/instances/" + name + "/instance.env");
    QString product = v["PRODUCT_CODE"], arch = v["ARCH"], model;
    int heads = v.value("GPU_MAX_OUTPUTS", "1").toInt();
    for (const auto &entry : products()) {
        const auto row = entry.toObject();
        if (row["product"] == product && row["architecture"] == arch && row["family"] == v["DEVICE"]) {
            model = row["model"].toString();
            break;
        }
    }
    auto fw = QFileInfo(v["FIRMWARE_IMG"]).fileName();
    auto version = QRegularExpression(R"((\d+\.\d+\.\d+(?:-beta\.\d+)?))").match(fw).captured();
    return {{"instance", name},
            {"product", product},
            {"model", model},
            {"ssh", v.value("SSH_PORT", "2225").toInt()},
            {"family", v["DEVICE"]},
            {"architecture", arch},
            {"firmware", fw},
            {"firmwarePath", v["FIRMWARE_IMG"]},
            {"montero", v["MONTERO"] == "1"},
            {"audioCard", v["AUDIO_CARD_NAME"]},
            {"version", version},
            {"heads", heads},
            {"display", v["DISPLAY_MODE"]},
            {"midi", !v["MIDI_PORT"].isEmpty()},
            {"legacy", !v["ENGINE_VNC_PORT"].isEmpty()}};
}
QJsonArray Host::list() const {
    QJsonArray result;
    QDir d(root + "/build/instances");
    for (auto name : d.entryList(QDir::Dirs | QDir::NoDotAndDotDot))
        if (d.exists(name + "/instance.env"))
            result.append(inspect(name));
    return result;
}

QJsonArray Host::runs() const {
    QJsonArray result;
    QDir runs(root + "/build/runs");
    for (auto id : runs.entryList(QDir::Dirs | QDir::NoDotAndDotDot)) {
        if (!runs.exists(id + "/run.json"))
            continue;
        try {
            result.append(status(id));
        } catch (const Error &e) {
            if (e.message != "not_running")
                result.append(QJsonObject{{"id", id}, {"error", e.message}});
        }
    }
    return result;
}

// A new connection per operation. Validate the VM on the very connection
// that will execute the command, including quit. Events do not reset timeouts.
QJsonValue qmp(const QJsonObject &r, QString op, QJsonObject args, int timeoutMs) {
    QLocalSocket s;
    QDeadlineTimer timeout(qMin(2500, timeoutMs));
    s.connectToServer(r["runtime"].toString() + "/qmp");
    if (!s.waitForConnected(qMin(500, timeoutMs)))
        throw Error{"not_running"};
    auto receive = [&]() {
        while (!s.canReadLine()) {
            if (timeout.hasExpired() || !s.waitForReadyRead(timeout.remainingTime()))
                throw Error{"qmp_timeout"};
        }
        return QJsonDocument::fromJson(s.readLine()).object();
    };
    auto send = [&](QString command, QJsonObject params = QJsonObject()) {
        QJsonObject request{{"execute", command}, {"arguments", params}};
        s.write(QJsonDocument(request).toJson(QJsonDocument::Compact) + "\n");
        s.flush();
        while (!timeout.hasExpired()) {
            auto reply = receive();
            if (reply.contains("event"))
                continue;
            if (!reply.contains("return"))
                throw Error{"qmp_error: " + reply["error"].toObject()["desc"].toString()};
            return reply.value("return");
        }
        throw Error{"qmp_timeout"};
    };
    if (!receive().contains("QMP"))
        throw Error{"invalid_qmp"};
    send("qmp_capabilities");
    if (send("query-uuid").toObject()["UUID"].toString() != r["id"].toString())
        throw Error{"stale_run"};
    return send(op, args);
}
QJsonObject Host::status(QString id, int timeoutMs) const {
    auto r = record(root, id);
    r["state"] = qmp(r, "query-status", {}, timeoutMs).toObject()["status"];
    return r;
}
QJsonObject Host::start(const Launch &opt) const {
    if (opt.instance.isEmpty())
        throw Error{"invalid_instance"};
    if (opt.display != "vnc" && opt.display != "egl-vnc")
        throw Error{"invalid_display"};
    QString id = QUuid::createUuid().toString(QUuid::WithoutBraces), out = dir(root, id);
    if (!QDir().mkpath(out) ||
        !QFile::setPermissions(out,
                               QFileDevice::ReadOwner | QFileDevice::WriteOwner | QFileDevice::ExeOwner))
        throw Error{"cannot create " + out};
    QTemporaryDir tmp("/tmp/qengine-XXXXXXXX");
    if (!tmp.isValid())
        throw Error{"cannot create runtime"};
    QString rt = tmp.path(), log = out + "/qemu.log";
    QLockFile launching(root + "/build/runs/start.lock");
    if (!launching.tryLock(10000))
        throw Error{"launch_busy"};
    RunEndpoints run{id, rt, out, {}};
    // Reserve all four together. Serialize the gap between closing the
    // reservations and QEMU binding them. Other launchers can still win,
    // so don't publish endpoints until the named QEMU answers.
    std::array<QTcpServer, 4> ports;
    int n = 0;
    for (QString key : {"ssh", "vnc", "midi", "legacy"}) {
        auto &port = ports[n++];
        if (!port.listen(QHostAddress::LocalHost) || port.serverPort() < 5900)
            throw Error{"no_port"};
        run.ports.insert(key, port.serverPort());
    }
    QemuCommand cmd(root, opt, opt.display == "vnc" ? "off" : "on", run);
    QFile logFile(log);
    if (!logFile.open(QFile::WriteOnly))
        throw Error{"cannot create " + log};
    logFile.write(cmd.messages.join('\n').toUtf8() + "\n");
    logFile.close();
    // startDetached loses the right to reap the child. Keep it until
    // publication so even a wedged QMP server can be killed without a PID
    // reuse race. Prepare everything before fork on the threaded desktop.
    QList<QByteArray> bytes{QFile::encodeName(QStandardPaths::findExecutable(cmd.program))};
    for (const auto &arg : cmd.args)
        bytes << arg.toLocal8Bit();
    QList<char *> argv;
    for (auto &arg : bytes)
        argv << arg.data();
    argv << nullptr;
    auto args = argv.data();
    auto cwd = QFile::encodeName(root);
    auto path = QFile::encodeName(log);
    int fd = cmd.lock.handle();
    for (auto &port : ports)
        port.close();
    pid_t pid = fork();
    if (pid < 0)
        throw Error{"launch_failed: " + log};
    if (!pid) {
        int input = open("/dev/null", O_RDONLY | O_CLOEXEC);
        int output = open(path.constData(), O_WRONLY | O_APPEND | O_CLOEXEC);
        if (setsid() < 0 || chdir(cwd.constData()) || fcntl(fd, F_SETFD, 0) < 0 || dup2(input, 0) < 0 ||
            dup2(output, 1) < 0 || dup2(output, 2) < 0)
            _exit(126);
        execv(args[0], args);
        _exit(127);
    }
    auto exited = [&] {
        if (!pid)
            return true;
        auto result = waitpid(pid, nullptr, WNOHANG);
        if (result == pid || (result < 0 && errno == ECHILD))
            pid = 0;
        return !pid;
    };
    auto reap = [](pid_t child) {
        while (waitpid(child, nullptr, 0) < 0 && errno == EINTR) {
        }
    };
    QJsonObject r{{"id", id},   {"instance", opt.instance}, {"runtime", rt},
                  {"log", log}, {"directory", out},         {"snapshot", opt.snapshot}};
    r["pid"] = pid;
    r["record"] = opt.record;
    r["hostAudio"] = opt.hostAudio;
    QDeadlineTimer deadline(20000);
    try {
        while (!QFile::exists(rt + "/qmp")) {
            if (deadline.hasExpired() || !QFile::exists(log) || exited())
                throw Error{"launch_failed: " + log};
            QThread::msleep(40);
        }
        for (auto it = cmd.settings.constBegin(); it != cmd.settings.constEnd(); ++it)
            r[it.key()] = it.value();
        if (!qmp(r, "query-status").toObject()["running"].toBool())
            throw Error{"not_running"};
        if (!opt.accelerator.isEmpty() && r["accelerator"] != opt.accelerator)
            throw Error{"accelerator_changed"};
        launching.unlock();
        // Reach the surface before Engine enumerates it. Subsequent operations
        // reconnect to midibridge and receive its cached lamp state.
        if (r.contains("midi")) {
            QLockFile writer(out + "/input.lock");
            if (!writer.tryLock())
                throw Error{"input_busy"};
            QTcpSocket midi;
            midi.connectToHost(QHostAddress::LocalHost, r["midi"].toInt());
            if (!midi.waitForConnected(1500))
                throw Error{"midi_unavailable"};
            midi.waitForReadyRead(10000);
        }
        QSaveFile f(out + "/run.json");
        auto json = QJsonDocument(r).toJson();
        if (!f.open(QFile::WriteOnly) || f.write(json) != json.size() || !f.commit())
            throw Error{"cannot save run"};
        std::thread(reap, pid).detach();
        tmp.setAutoRemove(false);
        return r;
    } catch (...) {
        for (int signal : {SIGTERM, SIGKILL}) {
            if (exited())
                break;
            ::kill(pid, signal);
            QDeadlineTimer grace(500);
            while (!exited() && !grace.hasExpired())
                QThread::msleep(10);
        }
        // Even SIGKILL can be delayed by uninterruptible disk I/O.
        if (!exited())
            std::thread(reap, pid).detach();
        throw;
    }
}
void Host::stop(QString id) const {
    auto r = record(root, id);
    QString rt = r["runtime"].toString();
    qmp(r, "quit");
    QDeadlineTimer timeout(10000);
    // Rootstock unlinks QMP before flushing its translation store. The
    // inherited instance lock only drops at exit. Never signal this PID.
    const auto pid = r["pid"].toInteger();
    while (QFile::exists(rt + "/qmp") || (pid > 0 && ::kill(pid, 0) == 0)) {
        if (timeout.hasExpired())
            throw Error{"stop_timeout"};
        QThread::msleep(50);
    }
    if (!QFile::copy(rt + "/console.log", dir(root, id) + "/console.log"))
        throw Error{"console_log_retained: " + rt};
    for (QString name : {"settings", "console.log", "serial.lock", "pointer.down"})
        QFile::remove(rt + "/" + name);
    QDir().rmdir(rt);
}
QJsonObject Host::guest(QString id, QString op, QStringList args, int timeout) const {
    QDeadlineTimer deadline(timeout);
    auto r = status(id, timeout);
    if (!r.contains("ssh"))
        throw Error{"network_disabled"};
    QString out = dir(root, id), key = out + "/guest_key", port = QString::number(r["ssh"].toInt());
    QProcess p;
    p.setWorkingDirectory(root);
    auto env = QProcessEnvironment::systemEnvironment();
    env.insert("QENGINE_RUNTIME", r["runtime"].toString());
    env.insert("QENGINE_TEST_DIR", out);
    env.insert("QENGINE_PRODUCT", r["product"].toString());
    env.insert("QENGINE_TEST_KEY", key);
    p.setProcessEnvironment(env);
    QStringList options{"-q",
                        "-i",
                        key,
                        "-o",
                        "BatchMode=yes",
                        "-o",
                        "IdentitiesOnly=yes",
                        "-o",
                        "StrictHostKeyChecking=no",
                        "-o",
                        "UserKnownHostsFile=/dev/null",
                        "-o",
                        "ConnectTimeout=5"};
    QString marker = QUuid::createUuid().toString(QUuid::WithoutBraces);
    if (op == "sshd" && args.isEmpty())
        p.start(root + "/scripts/test/sshd.sh", QStringList{});
    else if (op == "exec" && args.size() == 1) {
        // OpenSSH also reports 255 for transport errors. Mark remote completion
        // outside the command's subshell so even an explicit exit is preserved.
        p.start("ssh", options + QStringList{"-p", port, "root@127.0.0.1",
                                             "(\n" + args[0] + "\n); rc=$?; printf '" + marker +
                                                 "%d' \"$rc\" >&2"});
    } else if ((op == "put" || op == "get") && args.size() == 2) {
        int remote = op == "get" ? 0 : 1;
        if (!args[remote].startsWith('/'))
            throw Error{"expected_absolute_guest_path"};
        args[remote].prepend("root@127.0.0.1:");
        p.start("scp", options + QStringList{"-P", port, "--"} + args);
    } else
        throw Error{"invalid_guest_operation"};
    if (!p.waitForFinished(deadline.remainingTime())) {
        p.kill();
        p.waitForFinished();
        throw Error{"guest_timeout"};
    }
    QString err = QString::fromUtf8(p.readAllStandardError());
    int code = p.exitCode();
    if (p.exitStatus() != QProcess::NormalExit || code != 0)
        throw Error{"transport_failed: " + err};
    if (op == "exec") {
        int i = err.lastIndexOf(marker);
        if (i < 0)
            throw Error{"transport_failed: " + err};
        code = err.mid(i + marker.size()).toInt();
        err.truncate(i);
    }
    return {{"exit", code}, {"stdout", QString::fromUtf8(p.readAllStandardOutput())}, {"stderr", err}};
}
QJsonObject Host::wait(QString id, QString condition, int timeout) const {
    QDeadlineTimer deadline(timeout);
    if (condition == "application") {
        auto r = status(id, timeout);
        const auto info = inspect(r["instance"].toString());
        if (info["family"] != "mpc" && info["family"] != "mpc-sample")
            throw Error{"probe_unavailable"};
        // Observe two different samples from one UI process. A file left by
        // a stopped application or a live systemd unit is insufficient.
        QStringList last;
        while (!deadline.hasExpired()) {
            auto sample = guest(
                id, "exec", {"test -f /root/qengine-health.so || exit 42; cat /run/qengine-mpc.beat"},
                deadline.remainingTime());
            if (sample["exit"] == 42)
                throw Error{"probe_unavailable"};
            auto now = sample["stdout"].toString().trimmed().split(' ');
            if (sample["exit"] == 0 && now.size() == 2 && now.first().toInt() > 0) {
                if (last.size() == 2 && last.first() == now.first() &&
                    now.last().toULongLong() > last.last().toULongLong()) {
                    r["heartbeat"] = now.last();
                    return r;
                }
                last = now;
            }
            QThread::msleep(std::clamp<qint64>(deadline.remainingTime(), 0, 300));
        }
        throw Error{"timeout"};
    }
    if (condition != "running" && condition != "login" && condition != "guest")
        throw Error{"invalid_condition"};
    while (!deadline.hasExpired()) {
        auto r = status(id, deadline.remainingTime());
        if (condition == "running" && r["state"] == "running")
            return r;
        if (condition == "login" && read(r["runtime"].toString() + "/console.log").contains("login:"))
            return r;
        if (condition == "guest") {
            try {
                if (guest(id, "exec", {"true"}, qMin<qint64>(2000, deadline.remainingTime()))["exit"] ==
                    0)
                    return r;
            } catch (const Error &) {
            }
        }
        QThread::msleep(qMin<qint64>(150, deadline.remainingTime()));
    }
    throw Error{"timeout"};
}
} // namespace QEngine
