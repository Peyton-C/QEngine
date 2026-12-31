#include "launch.h"
#include <QtCore>
#include <csignal>
using namespace QEngine;
static volatile sig_atomic_t interrupted = 0;
static void interrupt(int sig) { interrupted = sig; }
static bool cancelled() { return interrupted != 0; }
static int number(QString s, int min, int max) {
    bool ok;
    int value = s.toInt(&ok);
    if (!ok || value < min || value > max)
        throw Error{"invalid_number"};
    return value;
}
static QJsonObject execute(Host h, QStringList a) {
    if (a.size() < 1)
        throw Error{"expected_command"};
    QString op = a.takeFirst();
    if (op == "build") {
        Build b;
        while (!a.isEmpty()) {
            auto flag = a.takeFirst();
            if (flag == "--force")
                b.force = true;
            else if (flag == "--binwalk")
                b.binwalk = true;
            else if (flag == "--montero")
                b.montero = true;
            else if (flag == "--no-montero")
                b.montero = false;
            else {
                if (a.isEmpty() || a.first().startsWith("--"))
                    throw Error{"missing value for " + flag};
                auto v = a.takeFirst();
                if (flag == "--name")
                    b.instance = v;
                else if (flag == "--firmware")
                    b.firmware = v;
                else if (flag == "--device")
                    b.family = v;
                else if (flag == "--product-code")
                    b.product = v;
                else if (flag == "--size")
                    b.size = v;
                else if (flag == "--audio-card-name")
                    b.audioCard = v;
                else
                    throw Error{"unknown option " + flag};
            }
        }
        signal(SIGINT, interrupt);
        signal(SIGTERM, interrupt);
        return h.build(b, cancelled,
                       [](const QByteArray &data) { fwrite(data.data(), 1, data.size(), stderr); });
    }
    if (op == "run" || op == "run-raw")
        return foreground(h, a, op == "run-raw");
    if (op == "list" && a.isEmpty())
        return {{"instances", h.list()}};
    if (op == "runs" && a.isEmpty())
        return {{"runs", h.runs()}};
    if (a.isEmpty())
        throw Error{"expected_instance_or_run"};
    QString id = a.takeFirst();
    if (op == "inspect" && a.isEmpty())
        return h.inspect(id);
    if (op == "start") {
        Launch l;
        l.instance = id;
        while (!a.isEmpty()) {
            QString k = a.takeFirst();
            if (k == "--write")
                l.snapshot = false;
            else if (k == "--fixture" && !a.isEmpty())
                l.fixture = QFileInfo(a.takeFirst()).absoluteFilePath();
            else if (k == "--record")
                l.record = true;
            else if (k == "--accel" && !a.isEmpty())
                l.accelerator = a.takeFirst();
            else if (k == "--display" && !a.isEmpty())
                l.display = a.takeFirst();
            else
                throw Error{"invalid_option: " + k};
        }
        signal(SIGINT, interrupt);
        signal(SIGTERM, interrupt);
        auto run = h.start(l);
        if (cancelled()) {
            h.stop(run["id"].toString());
            throw Error{"interrupted"};
        }
        return run;
    }
    if (op == "status" && a.isEmpty())
        return h.status(id);
    if (op == "stop" && a.isEmpty()) {
        h.stop(id);
        return {{"id", id}, {"state", "stopped"}};
    }
    if (op == "wait" && a.size() == 2)
        return h.wait(id, a[0], number(a[1], 1, 600000));
    if (op == "exec" || op == "put" || op == "get" || op == "sshd")
        return h.guest(id, op, a, 90000);
    auto r = h.status(id);
    if (op == "capture" && (a.size() == 1 || a.size() == 2)) {
        capture(r, QFileInfo(a[0]).absoluteFilePath(), a.size() == 2 ? number(a[1], 0, 15) : 0);
        return {{"path", a[0]}};
    }
    if (op == "press" || op == "tap") {
        signal(SIGINT, interrupt);
        signal(SIGTERM, interrupt);
        int head = 0;
        if (op == "tap" && a.size() >= 4 && a[a.size() - 2] == "--head") {
            head = number(a.takeLast(), 0, 15);
            a.removeLast();
        }
        int count = op == "press" ? 1 : 2;
        int ms = a.size() == count + 1 ? number(a.takeLast(), 10, 5000) : 180;
        if (a.size() != count)
            throw Error{"invalid_input"};
        if (op == "press")
            return press(r, a[0], ms, cancelled);
        tap(r, number(a[0], 0, 65535), number(a[1], 0, 65535), ms, cancelled, head);
        return {{"id", id}, {"released", true}};
    }
    throw Error{"invalid_command"};
}
int main(int argc, char **argv) {
    QCoreApplication app(argc, argv);
    auto a = app.arguments().mid(1);
    bool compact = !a.isEmpty() && a.first() == "--json";
    if (compact)
        a.removeFirst();
    QJsonObject result;
    try {
        Host host{qEnvironmentVariable("QENGINE_ROOT", QDir::currentPath())};
        if (a == QStringList{"run", "--list"} && !compact) {
            for (auto v : host.list()) {
                auto r = v.toObject();
                printf("  %-24s device=%-7s ssh=%d\n", qPrintable(r["instance"].toString()),
                       qPrintable(r["family"].toString()), r["ssh"].toInt());
            }
            return 0;
        }
        result = execute(host, a);
    } catch (const Error &e) {
        result = {{"error", e.message},
                  {"exit", e.message == "build_cancelled" ? 128 + int(interrupted) : 1}};
    }
    auto json = QJsonDocument(result).toJson(compact ? QJsonDocument::Compact : QJsonDocument::Indented);
    puts(json.constData());
    return result["exit"].toInt();
}
