#pragma once
#include <QJsonArray>
#include <QJsonObject>
#include <QStringList>
#include <functional>
#include <optional>

namespace QEngine {
struct Error {
    QString message;
};
struct Launch {
    QString instance, accelerator, display = "vnc", fixture;
    bool snapshot = true, record = false, hostAudio = false;
};
using Cancel = std::function<bool()>;
struct Build {
    enum Target { Any, New, Existing } target = Any;
    QString instance, firmware, family, product, audioCard, size;
    std::optional<bool> montero;
    bool force = false, binwalk = false;
};
struct Host {
    QString root;
    QJsonObject build(const Build &, const Cancel &cancel,
                      const std::function<void(const QByteArray &)> &log) const;
    QJsonArray products() const;
    void remove(QString name) const;
    QJsonObject inspect(QString name) const;
    QJsonArray list() const;
    QJsonArray runs() const;
    QJsonObject start(const Launch &) const;
    QJsonObject status(QString id, int timeoutMs = 2500) const;
    void stop(QString id) const;
    QJsonObject wait(QString id, QString condition, int timeoutMs) const;
    QJsonObject guest(QString id, QString operation, QStringList args, int timeoutMs) const;
};
QJsonValue qmp(const QJsonObject &run, QString command, QJsonObject args = {}, int timeoutMs = 2500);
void capture(const QJsonObject &run, QString path, int head = 0);
void tap(const QJsonObject &run, int x, int y, int ms, const Cancel &cancel, int head = 0);
QJsonObject press(const QJsonObject &run, QString control, int ms, const Cancel &cancel);
} // namespace QEngine
