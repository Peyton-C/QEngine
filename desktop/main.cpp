#include "DeviceController.hpp"
#include "GuestScreenItem.hpp"
#include <QGuiApplication>
#include <QQmlApplicationEngine>
#include <QQmlContext>
#include <QQuickStyle>
#include <QQuickWindow>

#ifdef QENGINE_DIRECT_TOUCH
void installDirectTouch(QWindow *window);
#endif

class InputLog : public QObject {
    bool eventFilter(QObject *object, QEvent *event) override {
        if (qobject_cast<QQuickWindow *>(object) && event->isPointerEvent())
            fprintf(stderr, "%s\n", qPrintable(QDebug::toString(event)));
        return false;
    }
};
int main(int argc, char **argv) {
    QGuiApplication app(argc, argv);
    QCoreApplication::setOrganizationName("QEngine");
    QCoreApplication::setApplicationName("QEngine");
    QQuickStyle::setStyle("Basic");
    QCommandLineParser parser;
    parser.addHelpOption();
    parser.addOption({"instance", "Select an existing instance", "name"});
    parser.addOption({"log-input", "Log pointer events"});
    parser.process(app);
    InputLog log;
    if (parser.isSet("log-input"))
        app.installEventFilter(&log);
    try {
        DeviceController device(qEnvironmentVariable("QENGINE_ROOT", QDir::currentPath()));
        if (parser.isSet("instance"))
            device.select(parser.value("instance"));
        qmlRegisterType<ContactItem>("QEngine", 1, 0, "ContactItem");
        qmlRegisterType<GuestScreenItem>("QEngine", 1, 0, "GuestScreenItem");
        QQmlApplicationEngine engine;
        engine.rootContext()->setContextProperty("device", &device);
        engine.load(QUrl("qrc:/Main.qml"));
        if (engine.rootObjects().isEmpty())
            return 1;
#ifdef QENGINE_DIRECT_TOUCH
        installDirectTouch(qobject_cast<QQuickWindow *>(engine.rootObjects().first()));
#endif
        return app.exec();
    } catch (const QEngine::Error &e) {
        qCritical() << e.message;
        return 1;
    }
}
