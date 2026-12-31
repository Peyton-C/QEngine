#include "DeviceController.hpp"
#include <QClipboard>
#include <QDesktopServices>
#include <QGuiApplication>
#include <QtConcurrent>

using namespace QEngine;

void DeviceController::showLayout(QString name) {
    if (busy || !layoutFiles.contains(name))
        return;
    Layout source;
    std::string error;
    if (!loadLayout(layoutFiles[name].toStdString(), source, error)) {
        fail(QString::fromStdString(error));
        return;
    }
    detach();
    selected.clear();
    message.clear();
    preview = name;
    loadPanel(source);
    emit changed();
}

void DeviceController::build(QVariantMap options, bool existing) {
    if (busy)
        return;
    Build b;
    b.target = existing ? Build::Existing : Build::New;
    b.force = existing;
    b.instance = options["instance"].toString();
    b.firmware = options["firmwarePath"].toString();
    b.product = options["product"].toString();
    b.family = options["family"].toString();
    b.montero = options["montero"].toBool();
    b.audioCard = options["audioCard"].toString();
    b.size = options["size"].toString();
    busy = true;
    buildName = b.instance;
    buildLog.clear();
    message.clear();
    cancelRequested = false;
    emit logChanged();
    emit changed();
    action.setFuture(QtConcurrent::run([this, b]() -> QString {
        try {
            host.build(
                b, [this] { return cancelRequested.load(); },
                [this](const QByteArray &bytes) {
                    QMetaObject::invokeMethod(
                        this,
                        [this, bytes] {
                            buildLog.append(QString::fromUtf8(bytes));
                            if (buildLog.size() > 128 * 1024)
                                buildLog = buildLog.right(96 * 1024);
                            emit logChanged();
                        },
                        Qt::QueuedConnection);
                });
            return {};
        } catch (const Error &e) {
            return e.message;
        }
    }));
}

void DeviceController::cancelBuild() {
    if (buildName.isEmpty())
        return;
    cancelling = true;
    cancelRequested = true;
    emit changed();
}

void DeviceController::remove(QString name) {
    if (busy)
        return;
    removing = name;
    busy = true;
    message.clear();
    emit changed();
    action.setFuture(QtConcurrent::run([host = host, name]() -> QString {
        try {
            host.remove(name);
            return {};
        } catch (const Error &e) {
            return e.message;
        }
    }));
}

void DeviceController::reveal(QString name) {
    if (!QDesktopServices::openUrl(QUrl::fromLocalFile(host.root + "/build/instances/" + name)))
        fail("Could not open instance folder");
}

void DeviceController::copySsh(int port) {
    QGuiApplication::clipboard()->setText(QString("ssh -p %1 root@localhost").arg(port));
}
