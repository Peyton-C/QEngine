#pragma once
#include "host.h"
#include <QFile>

namespace QEngine {
QStringList availableAccelerators(const QString &root, bool armhf);
bool validDisplay(const QString &mode);
void lockInstance(QFile &lock, QString dir);
QString rootUuid(QString image);
QMap<QString, QString> fields(QString path);

struct RunEndpoints {
    QString id, runtime, directory;
    QMap<QString, int> ports;
};

// Keep the descriptor open from the first settings read through QEMU's exit.
// The builders take flock on the same file, including for disposable runs.
struct QemuCommand {
    QFile lock;
    QString program;
    QStringList args;
    QJsonObject settings;
    QStringList messages;
    QemuCommand(const QString &root, const Launch &options, QString gl = {},
                const RunEndpoints &run = {});
    [[noreturn]] void exec();
};
QJsonObject foreground(const Host &host, QStringList args, bool raw);
} // namespace QEngine
