// Run against two disposable instances already started by the CLI.
#include "DeviceController.hpp"
#include "GuestScreenItem.hpp"
#include <QGuiApplication>
#include <QQmlApplicationEngine>
#include <QQmlContext>
#include <QQuickStyle>
#include <QQuickWindow>
#include <QtTest>

static QQuickItem *findItem(QQuickItem *parent, QString name) {
    if (parent->objectName() == name)
        return parent;
    for (auto child : parent->childItems())
        if (auto found = findItem(child, name))
            return found;
    return nullptr;
}
int main(int argc, char **argv) {
    QGuiApplication app(argc, argv);
    qInstallMessageHandler([](QtMsgType, const QMessageLogContext &, const QString &s) {
        fprintf(stderr, "%s\n", qPrintable(s));
    });
    QQuickStyle::setStyle("Basic");
    DeviceController device(QDir::currentPath());
    qmlRegisterType<GuestScreenItem>("QEngine", 1, 0, "GuestScreenItem");
    std::atomic<int> swaps{0};
    QQmlApplicationEngine engine;
    engine.rootContext()->setContextProperty("device", &device);
    engine.load(QUrl("qrc:/Main.qml"));
    if (engine.rootObjects().isEmpty())
        return 1;
    auto window = qobject_cast<QQuickWindow *>(engine.rootObjects().first());
    auto item = [&](QString id) {
        auto found = findItem(window->contentItem(), id);
        if (!found)
            qFatal("Missing %s", qPrintable(id));
        return found;
    };
    QObject::connect(
        window, &QQuickWindow::frameSwapped, window, [&] { ++swaps; }, Qt::DirectConnection);
    auto screen = qobject_cast<GuestScreenItem *>(item("lcd"));
    QTest::qWait(500);
    window->grabWindow().save("build/panel.png");
    if (argc == 1)
        return 0;
    bool playOnly = argc == 5 && QByteArray(argv[1]) == "--play";
    if (argc != 3 && !playOnly)
        return 2;
    auto attach = [&](QString name) {
        device.select(name);
        if (!QTest::qWaitFor(
                [&] { return device.property("connected").toBool() && screen->guestWidth() > 0; },
                15000))
            qFatal("No display: %s", qPrintable(device.property("message").toString()));
        if (!device.runInfo().value("snapshot").toBool())
            qFatal("Tests require disposable guests");
        device.control(true);
        if (!QTest::qWaitFor([&] { return device.writing(); }, 3000))
            qFatal("Cannot take control");
        QTest::qWait(600);
    };
    auto drag = [&](QString name) {
        auto target = item(name);
        auto at = target->mapToScene(QPointF(target->width() * .8, target->height() * .5)).toPoint();
        QTest::mousePress(window, Qt::LeftButton, {}, at);
        for (int i = 1; i <= 30; i++) {
            QTest::mouseMove(window, at + QPoint(-i, i * 2));
            QTest::qWait(16);
        }
        if (!target->property("held").toBool())
            qFatal("Missed drag");
    };
    if (playOnly) {
        auto id = QString::fromLocal8Bit(argv[2]);
        auto control = QString::fromLocal8Bit(argv[3]);
        try {
            auto run = QEngine::Host{QDir::currentPath()}.status(id);
            if (!run["snapshot"].toBool() || run["product"] != "JP24")
                return 2;
            attach(run["instance"].toString());
            if (device.runInfo()["id"] != id)
                return 2;
        } catch (const QEngine::Error &e) {
            qCritical() << e.message;
            return 1;
        }
        auto button = item(control);
        auto position = button->mapToScene(button->boundingRect().center()).toPoint();
        QTest::mousePress(window, Qt::LeftButton, {}, position);
        QTest::qWait(120);
        QTest::mouseRelease(window, Qt::LeftButton, {}, position);
        QTest::qWait(1800);
        qInfo() << control << button->property("lit") << button->property("light")
                << device.diagnostics();
        bool ok = device.writing() && (QByteArray(argv[4]) == "pause" ||
                                       (button->property("lit").toBool() && device.feedbackMs() >= 0));
        device.control(false);
        return ok ? 0 : 1;
    }
    attach(argv[1]);
    window->resize(1240, 820);
    QTest::qWait(300);
    window->grabWindow().save("build/live.png");
    QTest::keyClick(window, Qt::Key_S, Qt::ControlModifier | Qt::ShiftModifier);
    QTest::qWait(150);
    if (screen->width() < 600)
        qFatal("View switch failed");
    for (auto u : {0., 1.})
        for (auto v : {0., 1.}) {
            auto pos = screen->mapToScene(screen->mapFromGuestUv(u, v)).toPoint() +
                       QPoint(u ? -1 : 1, v ? -1 : 1);
            QTest::mouseClick(window, Qt::LeftButton, {}, pos);
            auto p = screen->lastGuestPoint();
            qInfo() << "corner" << p;
            if (qAbs(p.x() - u * (screen->guestWidth() - 1)) > 3 ||
                qAbs(p.y() - v * (screen->guestHeight() - 1)) > 3)
                qFatal("Bad corner");
        }
    QTest::mousePress(window, Qt::LeftButton, {},
                      screen->mapToScene(screen->mapFromGuestUv(.5, .5)).toPoint());
    if (!screen->pointerDown())
        qFatal("Missed LCD press");
    device.control(false);
    if (screen->pointerDown())
        qFatal("Stuck LCD");
    QTest::mouseRelease(window, Qt::LeftButton);
    QTest::keyClick(window, Qt::Key_S, Qt::ControlModifier | Qt::ShiftModifier);
    device.control(true);
    QTest::qWait(500);
    auto play = item("deck1.play");
    QTest::mouseClick(window, Qt::LeftButton, {},
                      play->mapToScene(play->boundingRect().center()).toPoint(), 100);
    QTest::qWait(300);
    QWindow other;
    other.resize(80, 80);
    auto cue = item("deck1.cue");
    QTest::mousePress(window, Qt::LeftButton, {},
                      cue->mapToScene(cue->boundingRect().center()).toPoint());
    if (!cue->property("held").toBool())
        qFatal("Missed cue press");
    other.show();
    other.requestActivate();
    if (!QTest::qWaitFor([&] { return !window->isActive() && !cue->property("held").toBool(); }, 2000))
        qFatal("Focus loss failed");
    other.hide();
    window->requestActivate();
    QTest::mouseRelease(window, Qt::LeftButton);
    QTest::qWait(100);
    drag("deck1.pitch");
    QTest::mouseRelease(window, Qt::LeftButton);
    auto initial = screen->uploadStats();
    auto initialUpdates = device.rfb().updates.load();
    swaps = 0;
    QElapsedTimer timer;
    timer.start();
    drag("deck1.jog");
    qInfo() << "jog ms" << timer.elapsed() << "swaps" << swaps.load() << "VNC updates"
            << device.rfb().updates.load() - initialUpdates << "staged bytes"
            << (screen->uploadStats().pixelsUploaded - initial.pixelsUploaded) * 4;
    if (!item("deck1.jog")->property("turns").toDouble())
        qFatal("No jog rotation");
    qInfo() << device.diagnostics();
    auto stats = screen->uploadStats();
    qInfo() << "RHI" << stats.usedRhiPartialUpload << "uploads" << stats.fullUploads
            << stats.partialUploads << "bytes" << stats.pixelsUploaded * 4 << "copies"
            << stats.stagingCopies << "last ms" << stats.lastUploadMs;
    attach(argv[2]);
    if (item("deck1.jog")->property("held").toBool())
        qFatal("Held after switch");
    QTest::mouseRelease(window, Qt::LeftButton);
    QTest::qWait(500);
    device.control(false);
    qInfo() << "Desktop check passed";
}
