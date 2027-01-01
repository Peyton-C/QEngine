// Desktop checks use disposable instances. See docs/DESKTOP.md.
#include "DeviceController.hpp"
#include "GuestScreenItem.hpp"
#include <QGuiApplication>
#include <QLocalServer>
#include <QQmlApplicationEngine>
#include <QQmlContext>
#include <QQuickStyle>
#include <QQuickWindow>
#include <QTcpServer>
#include <QtTest>
#include <ctime>
#ifdef Q_OS_MACOS
#include <mach/mach.h>
#endif

static qint64 residentBytes() {
#ifdef Q_OS_MACOS
    mach_task_basic_info_data_t info{};
    mach_msg_type_number_t count = MACH_TASK_BASIC_INFO_COUNT;
    if (task_info(mach_task_self(), MACH_TASK_BASIC_INFO, reinterpret_cast<task_info_t>(&info),
                  &count) == KERN_SUCCESS)
        return info.resident_size;
#elif defined(Q_OS_LINUX)
    QFile status("/proc/self/status");
    if (status.open(QFile::ReadOnly))
        for (auto line : status.readAll().split('\n'))
            if (line.startsWith("VmRSS:"))
                return line.simplified().split(' ').at(1).toLongLong() * 1024;
#endif
    return -1;
}

static QQuickItem *findItem(QQuickItem *parent, QString name) {
    if (parent->objectName() == name)
        return parent;
    for (auto child : parent->childItems())
        if (auto found = findItem(child, name))
            return found;
    return nullptr;
}
// Engine 5.4.0 JP24 library. Sample the two row backgrounds from
// staged pixels. Dirty bounds alone can span unrelated animations.
struct Selection {
    int first = -1, second = -1;
    std::atomic<bool> ready{false};
    std::atomic<qint64> sent{0}, elapsed{-1};

    void stage(const RfbClient::DirtyRegion &r) {
        auto sample = [&](int y, int &red) {
            if (900 >= r.x && 900 < r.x + r.w && y >= r.y && y < r.y + r.h)
                red = r.pixels[4 * ((y - r.y) * r.w + 900 - r.x)];
        };
        sample(106, first);
        sample(160, second);
    }
    void swap(qint64 now) {
        auto start = sent.load();
        if (!start)
            ready = first > 35 && second >= 0 && second < 20;
        else if (elapsed < 0 && first >= 0 && first < 20 && second > 35)
            elapsed = now - start;
    }
};

static void checkSelection() {
    Selection probe;
    probe.stage({1280, 800, 900, 106, 1, 1, {50, 0, 0, 255}});
    probe.stage({1280, 800, 900, 160, 1, 1, {0, 0, 0, 255}});
    probe.swap(90);
    if (!probe.ready)
        qFatal("Missing initial selection");
    probe.sent = 100;
    probe.stage({1280, 800, 890, 160, 1, 1, {50, 0, 0, 255}});
    probe.swap(110);
    probe.stage({1280, 800, 900, 160, 1, 1, {50, 0, 0, 255}});
    probe.swap(120);
    probe.stage({1280, 800, 900, 106, 1, 1, {0, 0, 0, 255}});
    if (probe.elapsed != -1)
        qFatal("Unrelated or partial update timed as selection");
    probe.swap(150);
    probe.swap(170);
    if (probe.elapsed != 50)
        qFatal("Missed first matching frame swap");
}

// Leave the incremental request unanswered. Input and shutdown must work
// even when the server is idle or has sent only part of a rectangle.
static void checkRfb() {
    QTcpServer server;
    if (!server.listen(QHostAddress::LocalHost))
        qFatal("Cannot listen for test viewer");
    RfbClient client;
    std::atomic<bool> failed{false};
    for (bool drop : {false, true}) {
        client.start({{"vnc", server.serverPort()}}, [] {}, [&](QString) { failed = true; });
        if (!server.waitForNewConnection(2000))
            qFatal("Viewer did not connect");
        auto peer = server.nextPendingConnection();
        peer->write("RFB 003.008\n");
        peer->write(QByteArray::fromHex("0101 00000000 00040004") + QByteArray(20, 0));
        peer->write(QByteArray::fromHex("00000001 00000000 00040004 00000000") + QByteArray(64, 0));
        auto receive = [&](int n) {
            if (!QTest::qWaitFor([&] { return peer->bytesAvailable() >= n; }, 2000))
                qFatal("Missing RFB bytes");
            return peer->read(n);
        };
        // Version, security, shared flag, format, encodings and two requests.
        if (!receive(12 + 1 + 1 + 20 + 16 + 20).endsWith(QByteArray::fromHex("03010000000000040004")))
            qFatal("Missing incremental request");
        QTest::qWait(100);
        if (peer->bytesAvailable() || client.updates != 1)
            qFatal("Unsolicited idle traffic");
        if (drop) {
            peer->abort();
            if (!QTest::qWaitFor([&] { return failed.load(); }, 2000))
                qFatal("Peer disconnect missed");
            client.disconnect();
            continue;
        }
        peer->write(QByteArray::fromHex("00000001 0000"));
        peer->flush();
        client.sendPointer(.25, .5, true);
        client.sendPointer(.25, .5, false);
        client.sendPointer(.75, .25, true);
        if (!client.flushPointer() || failed)
            qFatal("Pointer queue did not drain");
        client.disconnect();
        if (receive(24) != QByteArray::fromHex("050100010002 050000010002 050100030001 050000030001"))
            qFatal("Pointer order or final release incorrect");
    }
    qInfo() << "Idle RFB and disconnect checks passed";
}

int main(int argc, char **argv) {
    QGuiApplication app(argc, argv);
    if (argc == 2 && QByteArray(argv[1]) == "--rfb") {
        checkRfb();
        return 0;
    }
    QCoreApplication::setOrganizationName("QEngine");
    bool preferences = argc == 2 && QByteArray(argv[1]) == "--preferences";
    bool verify = argc == 2 && QByteArray(argv[1]) == "--verify-preferences";
    QCoreApplication::setApplicationName(preferences || verify ? "preferences-check" : "desktop-check");
    if (preferences)
        QSettings().clear();
    qInstallMessageHandler([](QtMsgType, const QMessageLogContext &, const QString &s) {
        fprintf(stderr, "%s\n", qPrintable(s));
    });
    QQuickStyle::setStyle("Basic");
    DeviceController device(QDir::currentPath());
    qmlRegisterType<ContactItem>("QEngine", 1, 0, "ContactItem");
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
    auto slideCue = [&](QString deck, bool enabled) {
        auto cue = item(deck + "cue"), play = item(deck + "play");
        auto from = cue->mapToScene(cue->boundingRect().center()).toPoint();
        auto to = play->mapToScene(play->boundingRect().center()).toPoint();
        QTest::mousePress(window, Qt::LeftButton, {}, from);
        if (!cue->property("held").toBool())
            qFatal("Missed Cue");
        QTest::mouseMove(window, to);
        if (play->property("held").toBool() != enabled || cue->property("held").toBool() == enabled)
            qFatal("Cue slide failed on %s", qPrintable(deck));
        QTest::mouseRelease(window, Qt::LeftButton, {}, to);
        if (play->property("held").toBool() || cue->property("held").toBool())
            qFatal("Transport stuck after slide");
    };
    auto slidePad = [&](QQuickItem *pad, bool enabled) {
        auto at = [&](int i) {
            return pad
                ->mapToScene({pad->width() * (i % 2 ? .75 : .25), pad->height() * (i / 2 ? .75 : .25)})
                .toPoint();
        };
        QTest::mousePress(window, Qt::LeftButton, {}, at(0));
        for (int i : {1, 3, 2}) {
            QTest::mouseMove(window, at(i));
            if (pad->property("hitQuarter").toInt() != (enabled ? i : 0))
                qFatal("Wrong pad quadrant");
        }
        QTest::mouseRelease(window, Qt::LeftButton, {}, at(2));
        if (pad->property("held").toBool())
            qFatal("Pad stuck after slide");
    };
    auto latchPad = [&](QQuickItem *pad) {
        auto corner = pad->mapToScene({pad->width() * .75, pad->height() * .25}).toPoint();
        QTest::mouseClick(window, Qt::RightButton, {}, corner);
        if (!pad->property("latched").toBool() || pad->property("hitQuarter").toInt() != 1)
            qFatal("Wrong latched pad zone");
    };
    if (preferences || verify) {
        auto prefs = window->findChild<QObject *>("preferences");
        if (!prefs)
            qFatal("Missing preferences");
        if (verify) {
            if (device.property("useGl").toBool() || device.property("autoControl").toBool() ||
                device.property("hostAudio").toBool() || device.property("haptics").toBool() ||
                prefs->property("hideEmptyPanels").toBool() || prefs->property("mouseSlides").toBool() ||
                prefs->property("buttonLatch").toBool() ||
                prefs->property("sensitivity").toDouble() != 1.7 ||
                !window->property("inspect").toBool() || window->property("sidebar").toBool() ||
                !window->property("screenOnly").toBool() ||
                prefs->property("acceleratorArm64") != "tcg" ||
                !prefs->property("acceleratorArmv7").toString().isEmpty())
                qFatal("Preferences not restored");
            qInfo() << "Preferences restored";
        } else {
            auto button = item("openSettings");
            QTest::mouseClick(window, Qt::LeftButton, {},
                              button->mapToScene(button->boundingRect().center()).toPoint());
            QTest::qWait(200);
            if (!device.property("autoControl").toBool() || !device.property("useGl").toBool())
                qFatal("Input and graphics should default to enabled");
            if (!item("acceleratorArm64")->isVisible() || !item("acceleratorArmv7")->isVisible())
                qFatal("Settings did not open");
            window->grabWindow().save("build/settings.png");
            if (!QTest::qWaitFor([&] { return !device.property("accelerators").toMap().isEmpty(); }))
                qFatal("Accelerator probe did not complete");
            auto options = device.property("accelerators").toMap();
            for (QString arch : {"armhf", "arm64"}) {
                auto values = options[arch].toStringList();
                auto combo = item(arch == "armhf" ? "acceleratorArmv7" : "acceleratorArm64");
                if (combo->property("count").toInt() != values.size() + 1)
                    qFatal("Accelerator choices do not match the host");
                if ((arch == "armhf" && (values.contains("hvf") || values.contains("rootstock"))) ||
                    (QSysInfo::currentCpuArchitecture() == "x86_64" &&
                     (values.contains("hvf") || values.contains("kvm"))))
                    qFatal("Invalid accelerator list");
            }
            qInfo() << options;
            prefs->setProperty("acceleratorArm64", "tcg");
            if (window->property("row").value<QJSValue>().property("architecture").toString() ==
                    "arm64" &&
                options["arm64"].toStringList().contains("tcg") &&
                device.property("accelerator") != "tcg")
                qFatal("Selected arm64 backend did not reach the launcher");
            device.showLayout("Prime 4 G2");
            auto panel = item("devicePanel");
            auto toggle = item("hideEmptyPanels");
            if (!toggle->property("checked").toBool() || !panel->clip())
                qFatal("Empty side panels should be hidden by default");
            const auto height = panel->implicitHeight();
            QTest::mouseClick(window, Qt::LeftButton, {},
                              toggle->mapToScene(toggle->boundingRect().center()).toPoint());
            if (panel->clip() || panel->implicitHeight() <= height)
                qFatal("Side panel did not reappear");
            for (auto name : {"mouseSlides", "buttonLatch"}) {
                auto option = item(name);
                if (!option->property("checked").toBool())
                    qFatal("%s should default on", name);
                QTest::mouseClick(window, Qt::LeftButton, {},
                                  option->mapToScene(option->boundingRect().center()).toPoint());
            }
            prefs->setProperty("autoControl", false);
            prefs->setProperty("audio", false);
            prefs->setProperty("haptics", false);
            prefs->setProperty("gl", false);
            prefs->setProperty("sensitivity", 1.7);
            window->setProperty("sidebar", false);
            window->setProperty("inspect", true);
            window->setProperty("screenOnly", true);
            QTest::qWait(800);
            if (QProcess::execute(app.applicationFilePath(), {"--verify-preferences"}) != 0)
                qFatal("Preferences check failed");
        }
        return 0;
    }
    if (argc == 2 && QByteArray(argv[1]) == "--layouts") {
        checkSelection();
        auto names = device.property("layouts").toStringList();
        const auto root = QDir::currentPath();
        LayoutCatalog catalog(root + "/layouts");
        if (catalog.names.value("NH08S") != "Mixstream Pro+" ||
            catalog.names.value("JC11S") != "Prime 4+" ||
            catalog.names.value("ACVG") != "MPC Live III" ||
            catalog.names.value("RMZ2") != "RANE SYSTEM ONE")
            qFatal("Incorrect product or variant association");
        for (const auto &name : names) {
            device.showLayout(name);
            QTest::qWait(100);
            auto data = device.property("panel").toMap();
            if (data["name"] != name || data["lcd"].toList().size() != 4 ||
                data["controls"].toList().isEmpty() || data["bezel"].toMap()["bands"].toList().isEmpty())
                qFatal("Missing layout %s", qPrintable(name));
            const auto &layout = catalog.panels[name];
            const bool emptyFront = name == "Prime 4 G2" || name == "SC Live 2" || name == "SC Live 4";
            const auto height = emptyFront ? layout.faces.front().rect.w : layout.size.y;
            if (item("devicePanel")->implicitHeight() != height)
                qFatal("Incorrect panel height on %s", qPrintable(name));
            auto checkRgb = [&](QString id, int channel, int note) {
                auto control = item(id);
                device.lamp(channel, note, "#9b27ff", true);
                device.lamp(channel, note, {}, false);
                if (control->property("rim").value<QColor>() != QColor("#9b27ff"))
                    qFatal("Wrong RGB feedback on %s %s", qPrintable(name), qPrintable(id));
                device.lamp(channel, note, "#000000", false);
                device.lamp(channel, note, {}, true);
                auto rim = control->property("rim").value<QColor>();
                if (control->property("lit").toBool() || rim.value() > 50)
                    qFatal("Lamp stayed on for %s %s", qPrintable(name), qPrintable(id));
            };
            if (name.startsWith("SC5000") || name.startsWith("SC6000"))
                checkRgb("jog", 0, 40);
            if (name == "Prime 4 G2" || name == "RANE SYSTEM ONE") {
                auto checkMeter = [&](int value, int bars, int peak) {
                    device.level(0, 8, value);
                    device.level(15, 6, value);
                    for (auto id : {"ch1.meter", "main.left"}) {
                        auto meter = item(id);
                        if (meter->property("bars").toInt() != bars ||
                            meter->property("peak").toInt() != peak)
                            qFatal("Wrong meter reading on %s %s for %d", qPrintable(name), id, value);
                    }
                };
                checkMeter(4, 4, 0);
                checkMeter(74, 4, 6);
                checkMeter(50, 0, 4);
                if (name == "Prime 4 G2") {
                    checkMeter(10, 10, 0);
                    checkMeter(120, 10, 10);
                } else
                    checkMeter(98, 8, 8);
                checkMeter(0, 0, 0);
            }
            if (name.startsWith("Prime 4")) {
                bool g2 = name == "Prime 4 G2";
                for (int side = 0; side < 2; ++side) {
                    QString deck = QString("deck%1.").arg(side + 1);
                    checkRgb(deck + "jog", 4 + side, g2 ? 18 : 33);
                    for (int layer = 0; layer < 2; ++layer) {
                        auto id = deck + (layer ? "deck_b" : "deck_a");
                        auto element = catalog.panels[name].findElement(id.toStdString());
                        if (!element)
                            qFatal("Missing %s on %s", qPrintable(id), qPrintable(name));
                        auto midi = element->p["midi"].toObject();
                        int note = g2 ? 47 + 2 * side + layer : 28 + side + 2 * layer;
                        if (midi["ch"] != 15 || midi["note"] != note)
                            qFatal("Wrong deck selector on %s %s", qPrintable(name), qPrintable(id));
                    }
                }
                if (g2)
                    checkRgb("deck1.play", 4, 1);
            }
            if (name == "Prime 4 G2") {
                auto centre = [&](QString id) {
                    auto button = item(id);
                    return button->mapToScene(button->boundingRect().center()).toPoint();
                };
                auto cue = centre("deck1.cue"), play = centre("deck1.play");
                auto shift = centre("deck1.shift");
                auto held = [&](QString id) { return item(id)->property("held").toBool(); };
                QTest::mouseClick(window, Qt::RightButton, {}, shift);
                QTest::mouseClick(window, Qt::LeftButton, {}, shift);
                QTest::mouseClick(window, Qt::RightButton, {}, cue);
                QTest::mousePress(window, Qt::LeftButton, {}, play);
                if (!held("deck1.shift") || !held("deck1.cue") || !held("deck1.play"))
                    qFatal("Latched buttons did not combine with a normal press");
                QTest::mouseRelease(window, Qt::LeftButton, {}, play);
                QTest::mouseClick(window, Qt::RightButton, {}, cue);
                if (!held("deck1.shift") || held("deck1.cue") || held("deck1.play"))
                    qFatal("Individual button release failed");
                QTest::mouseClick(window, Qt::RightButton, {}, cue);
                window->grabWindow().save("build/latched.png");
                QTest::keyClick(window, Qt::Key_Escape);
                if (held("deck1.shift") || held("deck1.cue"))
                    qFatal("Escape left a button latched");
                auto prefs = window->findChild<QObject *>("preferences");
                QTest::mouseClick(window, Qt::RightButton, {}, shift);
                prefs->setProperty("buttonLatch", false);
                QTest::mouseClick(window, Qt::RightButton, {}, cue);
                if (held("deck1.shift") || held("deck1.cue"))
                    qFatal("Latch still active after disabling it");
                prefs->setProperty("buttonLatch", true);
                QTest::mousePress(window, Qt::LeftButton, {}, cue);
                QTest::mouseMove(window, centre("deck2.play"));
                if (!item("deck1.cue")->property("held").toBool() ||
                    item("deck2.play")->property("held").toBool())
                    qFatal("Cue transferred to a different deck");
                QTest::mouseMove(window, play);
                device.release();
                if (item("deck1.play")->property("held").toBool())
                    qFatal("Play stuck after canceling slide");
                QTest::mouseRelease(window, Qt::LeftButton, {}, play);
                auto finger = QTest::touchEvent(window, QTest::createTouchDevice(), false);
                finger.press(0, cue).commit();
                finger.move(0, play).commit();
                if (!item("deck1.cue")->property("held").toBool() ||
                    item("deck1.play")->property("held").toBool())
                    qFatal("Mouse slide interfered with touch");
                finger.release(0, play).commit();
                auto paddle = item("fx1.paddle");
                auto at = [&](double y) {
                    return paddle->mapToScene({paddle->width() / 2, paddle->height() * y}).toPoint();
                };
                QTest::mouseClick(window, Qt::LeftButton, {}, at(.1));
                device.release();
                if (paddle->property("value").toDouble() != 1)
                    qFatal("Paddle did not latch");
                QTest::mouseClick(window, Qt::LeftButton, {}, at(.5));
                if (paddle->property("value").toDouble() != .5)
                    qFatal("Paddle did not unlock");
                QTest::mousePress(window, Qt::LeftButton, {}, at(.9));
                if (paddle->property("value").toDouble() != 0)
                    qFatal("Momentary paddle missed");
                QTest::mouseRelease(window, Qt::LeftButton, {}, at(.9));
                if (paddle->property("value").toDouble() != .5)
                    qFatal("Momentary paddle stuck");
                auto wheel = [&](QString id, int delta) {
                    auto control = item(id);
                    auto pt = control->mapToScene(control->boundingRect().center());
                    QWheelEvent event(pt, window->mapToGlobal(pt.toPoint()), {}, {0, delta},
                                      Qt::NoButton, Qt::NoModifier, Qt::NoScrollPhase, false);
                    QCoreApplication::sendEvent(window, &event);
                    return control->property("value").toDouble();
                };
                for (QString id : {"deck1.pitch", "crossfader", "ch1.volume"})
                    if (!item(id)->property("mappedMovement").toBool() || wheel(id, 120) <= .5 ||
                        wheel(id, -120) != .5)
                        qFatal("Wheel failed on %s", qPrintable(id));
                if (wheel("ch1.eq.mid", 120) != .5 || wheel("ch1.eq.mid", 120) <= .5 ||
                    wheel("ch1.eq.mid", -120) != .5)
                    qFatal("EQ centre detent failed");
            }
            for (QString prefix : {"", "deck1.", "deck2."}) {
                if (layout.findElement((prefix + "cue").toStdString()) &&
                    layout.findElement((prefix + "play").toStdString()))
                    slideCue(prefix, true);
            }
            if (name == "Prime 4 G2" || name == "MPC Live III" || name == "MPC XL") {
                const bool prime = name == "Prime 4 G2";
                auto pad = item(prime ? "deck2.pad1" : "pad1");
                QStringList colors{"#ff0000", "#00ff00", "#0000ff", "#ffff00"};
                for (int i = 0; i < 4; ++i)
                    device.lamp(prime ? 9 : 16, i, colors[i], true);
                auto parts = pad->property("quarters").value<QJSValue>().toVariant().toStringList();
                if (!prime)
                    colors = colors.mid(2) + colors.mid(0, 2);
                if (parts != colors)
                    qFatal("Missing quadrant colours on %s", qPrintable(name));
                slidePad(pad, true);
                latchPad(pad);
                device.release();
                if (pad->property("held").toBool())
                    qFatal("Latched pad stuck after release");
                auto prefs = window->findChild<QObject *>("preferences");
                prefs->setProperty("mouseSlides", false);
                slidePad(pad, false);
                if (prime)
                    slideCue("deck1.", false);
                prefs->setProperty("mouseSlides", true);
            }
            if (name == "MPC XL" || name == "RANE SYSTEM ONE") {
                bool mapped = name == "RANE SYSTEM ONE";
                QString id = mapped ? "ch1.scroll" : "track_encoder";
                auto element = catalog.panels[name].findElement(id.toStdString());
                if (!element || element->relativeCc() != (mapped ? 0 : -1) ||
                    item(id)->property("mappedMovement").toBool() != mapped)
                    qFatal("Incorrect encoder mapping for %s", qPrintable(id));
            }
            if (name == "Prime 4 G2" || name == "MPC Live III" || name == "RANE SYSTEM ONE") {
                for (int width : {1500, 2400}) {
                    window->resize(width, width * 16 / 25);
                    QTest::qWait(300);
                    auto prefix = "build/" + name + "-" + QString::number(width);
                    window->grabWindow().save(prefix + ".png");
                    if (name == "RANE SYSTEM ONE") {
                        auto jog = item("deck1.platter");
                        auto pt =
                            jog->mapToScene(QPointF(jog->width() * .85, jog->height() * .5)).toPoint();
                        double start = jog->property("turns").toDouble();
                        QTest::mousePress(window, Qt::LeftButton, {}, pt);
                        auto end =
                            jog->mapToScene(QPointF(jog->width() * .5, jog->height() * .85)).toPoint();
                        for (int step = 1; step <= 10; ++step) {
                            QTest::mouseMove(window, pt + (end - pt) * step / 10);
                            QTest::qWait(18);
                        }
                        QTest::qWait(150);
                        QTest::mouseRelease(window, Qt::LeftButton, {}, end);
                        if (std::abs(jog->property("turns").toDouble() - start) < .15)
                            qFatal("Platter did not turn");
                        window->grabWindow().save(prefix + "-turned.png");
                    }
                }
            }
        }
        device.select("no-such-product");
        if (window->property("panelMode").toBool() || !screen->isVisible())
            qFatal("Unknown product lost screen fallback");
        qInfo() << "Rendered layouts" << names.size();
        return 0;
    }
    if (argc == 1)
        return 0;
    if (argc == 3 && QByteArray(argv[1]) == "--library") {
        QEngine::Host host{QDir::currentPath()};
        if (!host.list().isEmpty() || !QFileInfo(argv[2]).isFile())
            qFatal("Use an empty test library and a JP24 firmware image");
        auto click = [&](QString id) {
            auto button = item(id);
            if (!button->isEnabled() || !button->isVisible())
                qFatal("Cannot click %s", qPrintable(id));
            QTest::mouseClick(window, Qt::LeftButton, {},
                              button->mapToScene(button->boundingRect().center()).toPoint());
            QTest::qWait(200);
        };
        auto wait = [&](std::function<bool()> ready, int ms = 10000) {
            if (!QTest::qWaitFor(ready, ms))
                qFatal("Timeout: %s %s", qPrintable(device.property("message").toString()),
                       qPrintable(device.property("buildLog").toString().right(1000)));
        };
        auto idle = [&] { return !device.property("busy").toBool(); };
        auto success = [&] {
            wait(idle, 600000);
            if (!device.property("message").toString().isEmpty())
                qFatal("Action failed: %s %s", qPrintable(device.property("message").toString()),
                       qPrintable(device.property("buildLog").toString().right(1500)));
        };
        for (auto name : device.property("layouts").toStringList()) {
            device.showLayout(name);
            QTest::qWait(300);
            if (device.property("preview") != name || !window->property("panelMode").toBool())
                qFatal("No preview");
            window->grabWindow().save("build/" + name + ".png");
        }
        click("newDevice");
        auto products = device.property("products").toList();
        for (int i = 0; i < products.size(); ++i)
            if (products[i].toMap()["product"] == "JP24")
                item("product")->setProperty("currentIndex", i);
        QString name = "desktop-" + QUuid::createUuid().toString(QUuid::Id128).left(8);
        item("firmware")->setProperty("text", QFileInfo(argv[2]).absoluteFilePath());
        item("instanceName")->setProperty("text", name);
        QTest::qWait(200);
        window->grabWindow().save("build/new.png");
        click("submitBuild");
        success();
        wait([&] {
            return device.property("selected") == name &&
                   !device.property("instances").toList().isEmpty();
        });
        click("buildAction");
        auto row = host.inspect(name).toVariantMap();
        if (row["product"] != "JP24" || device.property("buildLog").toString().isEmpty())
            qFatal("Creation failed");
        qInfo() << "Created" << name;
        auto context = [&] {
            auto button = item("row-" + name);
            QTest::mouseClick(window, Qt::RightButton, {},
                              button->mapToScene(QPointF(50, 24)).toPoint());
            QTest::qWait(200);
        };
        device.build(row, false);
        wait(idle);
        if (!device.property("message").toString().contains("already exists"))
            qFatal("Duplicate creation was accepted");
        auto boot = [&] {
            click("power");
            success();
            wait(
                [&] {
                    return device.property("connected").toBool() && device.console().contains("login:");
                },
                120000);
            qInfo() << "Booted" << device.runInfo()["accelerator"] << device.runInfo()["display"];
            device.remove(name);
            wait(idle);
            if (!device.property("message").toString().contains("cannot lock"))
                qFatal("Removed a running guest");
            click("power");
            success();
            wait([&] {
                return device.runInfo().isEmpty() &&
                       !device.property("instances").toList().first().toMap()["running"].toBool();
            });
        };
        boot();
        context();
        click("editDevice");
        item("firmware")->setProperty("text", QDir::currentPath() + "/missing.img");
        click("submitBuild");
        wait(idle);
        if (!device.property("message").toString().contains("missing firmware"))
            qFatal("Expected failed rebuild");
        click("buildAction");
        context();
        click("rebuildDevice");
        wait([&] { return device.property("buildLog").toString().contains("Identifying"); });
        click("buildAction");
        wait(idle, 60000);
        if (device.property("message") != "build_cancelled" || host.inspect(name).toVariantMap() != row)
            qFatal("Cancellation failed");
        click("buildAction");
        qInfo() << "Rebuild failure and cancellation preserved settings";
        boot();
        context();
        click("editDevice");
        click("advanced");
        click("montero");
        click("submitBuild");
        success();
        if (!host.inspect(name)["montero"].toBool())
            qFatal("Edit not saved");
        click("buildAction");
        context();
        click("removeDevice");
        if (host.list().isEmpty())
            qFatal("Removed without confirmation");
        QTest::keyClick(window, Qt::Key_Escape);
        QTest::qWait(250);
        if (host.list().isEmpty())
            qFatal("Cancelled removal deleted the instance");
        context();
        click("removeDevice");
        click("confirmRemoval");
        success();
        if (!host.list().isEmpty())
            qFatal("Removal failed");
        qInfo() << "Library workflow passed";
        return 0;
    }
    bool playOnly = argc == 5 && QByteArray(argv[1]) == "--play";
    bool ownership = argc == 5 && QByteArray(argv[1]) == "--ownership";
    bool switching = argc == 4 && QByteArray(argv[1]) == "--switch";
    if (argc != 3 && !playOnly && !ownership && !switching)
        return 2;
    auto attach = [&](QString name) {
        device.select(name);
        if (!QTest::qWaitFor(
                [&] { return device.property("connected").toBool() && screen->guestWidth() > 0; },
                15000))
            qFatal("No display: %s", qPrintable(device.property("message").toString()));
        if (!device.runInfo().value("snapshot").toBool())
            qFatal("Tests require disposable guests");
        if (!QTest::qWaitFor([&] { return device.writing(); }, 3000))
            qFatal("Cannot take control");
        QTest::qWait(600);
    };
    if (argc == 3 && QByteArray(argv[1]) == "--slides") {
        attach(argv[2]);
        const auto product = device.runInfo()["product"];
        if (product == "JP24") {
            slideCue("deck1.", true);
            QTest::qWait(400);
            slidePad(item("deck2.pad1"), true);
        } else if (product == "ACVG" || product == "ACVC") {
            slidePad(item("pad1"), true);
        } else
            qFatal("Use a JP24, ACVG or ACVC guest");
        QTest::qWait(400);
        return 0;
    }
    if (argc == 3 && QByteArray(argv[1]) == "--decks") {
        attach(argv[2]);
        for (auto side : {"deck1.", "deck2."}) {
            auto jog = item(QString(side) + "jog");
            if (!QTest::qWaitFor([&] { return !jog->property("rgb").toString().isEmpty(); }, 5000))
                qFatal("Missing initial jog colour on %s", side);
            for (auto layer : {"deck_b", "deck_a"}) {
                auto button = item(QString(side) + layer);
                auto before = jog->property("rim").value<QColor>();
                QTest::mouseClick(window, Qt::LeftButton, {},
                                  button->mapToScene(button->boundingRect().center()).toPoint(), 150);
                if (!QTest::qWaitFor([&] { return jog->property("rim").value<QColor>() != before; },
                                     15000))
                    qFatal("Platter did not change on %s%s", side, layer);
                QTest::qWait(500);
            }
        }
        qInfo() << "Both Prime 4 deck selectors and rings passed";
        return 0;
    }
    if (switching) {
        attach(argv[2]);
        auto run = device.runInfo()["id"];
        auto signalPresent = [&] {
            for (auto id : {"ch1.meter", "main.left", "main.right"})
                if (!item(id)->property("bars").toInt())
                    return false;
            return true;
        };
        bool playing = signalPresent();
        auto volume = item("ch1.volume");
        auto pt = volume->mapToScene({volume->width() / 2, volume->height() * .2}).toPoint();
        QTest::mouseClick(window, Qt::LeftButton, {}, pt);
        double value = volume->property("value").toDouble();
        if (value < .7)
            qFatal("Volume did not move");
        for (int i = 0; i < 3; ++i) {
            device.select(argv[3]);
            QTest::qWait(1800);
            if (item("ch1.volume")->property("value").toDouble() == value)
                qFatal("Volume leaked to another guest");
            attach(argv[2]);
            if (device.runInfo()["id"] != run ||
                item("ch1.volume")->property("value").toDouble() != value)
                qFatal("Mixer lost on switch");
            if (playing && !QTest::qWaitFor(signalPresent, 2000))
                qFatal("Meter signal lost on switch");
            QTest::qWait(1200);
        }
        qInfo() << "Guest switch passed, checked live meters:" << playing;
        return 0;
    }
    if (argc == 3 && QByteArray(argv[1]) == "--feedback") {
        attach(argv[2]);
        const auto product = device.runInfo()["product"].toString();
        if (product != "ACVG" && product != "JP24")
            qFatal("Use a JP24 or ACVG guest");
        // Each pad gets four distinct SysEx messages on reconnect. An
        // unlit quadrant must still have received an explicit off message.
        for (int i = 0; i < 16; ++i) {
            auto id = product == "ACVG" ? QString("pad%1").arg(i + 1)
                                        : QString("deck%1.pad%2").arg(i / 8 + 1).arg(i % 8 + 1);
            auto parts = item(id)->property("quarters").value<QJSValue>();
            for (int j = 0; j < 4; ++j)
                if (parts.property(j).isUndefined())
                    qFatal("Missing %s quadrant %d", qPrintable(id), j);
        }
        qInfo() << product << "received all 64 pad quadrants";
        auto button = item("openConsole");
        QTest::mouseClick(window, Qt::LeftButton, {},
                          button->mapToScene(button->boundingRect().center()).toPoint());
        QTest::qWait(200);
        auto input = item("consoleInput");
        const auto before = device.console();
        if (!input->hasActiveFocus())
            qFatal("Console input did not get focus");
        QTest::keyClick(window, Qt::Key_Return);
        if (!QTest::qWaitFor([&] { return device.console() != before; }, 3000))
            qFatal("No serial response");
        QTest::keyClick(window, Qt::Key_Escape);
        device.control(false);
        if (device.sendConsoleLine("").isEmpty())
            qFatal("Console allowed input after release");
        return 0;
    }
    if (argc == 3 && QByteArray(argv[1]) == "--selection") {
        auto probe = std::make_shared<Selection>();
        auto now = [] {
            return std::chrono::duration_cast<std::chrono::microseconds>(
                       std::chrono::steady_clock::now().time_since_epoch())
                .count();
        };
        QObject::connect(
            screen, &GuestScreenItem::regionStaged, window,
            [probe](const RfbClient::DirtyRegion &r) { probe->stage(r); }, Qt::DirectConnection);
        QObject::connect(
            window, &QQuickWindow::frameSwapped, window, [probe, now] { probe->swap(now()); },
            Qt::DirectConnection);
        QObject::connect(
            screen, &GuestScreenItem::guestPointerSent, window, [probe, now](int x, int y, bool down) {
                if (down && !probe->sent && probe->ready && qAbs(x - 800) < 5 && qAbs(y - 160) < 5)
                    probe->sent = now();
            });
        // A direct render-thread callback records the first matching swap.
        // Wake the GUI loop on swaps, including ones queued before exec().
        auto waitForSwap = [&](auto matches, int timeout) {
            QEventLoop loop;
            QTimer timer;
            timer.setSingleShot(true);
            QObject::connect(&timer, &QTimer::timeout, &loop, &QEventLoop::quit);
            QObject::connect(
                window, &QQuickWindow::frameSwapped, &loop,
                [&] {
                    if (matches())
                        loop.quit();
                },
                Qt::QueuedConnection);
            timer.start(timeout);
            if (!matches())
                loop.exec();
            return matches();
        };
        window->setProperty("screenOnly", true);
        auto expected = QEngine::Host{QDir::currentPath()}.status(argv[2]);
        if (!expected["snapshot"].toBool())
            return 2;
        attach(expected["instance"].toString());
        auto run = device.runInfo();
        if (run["id"] != QString::fromLocal8Bit(argv[2]))
            return 1;
        if (run["product"] != "JP24" || screen->guestWidth() != 1280 || screen->guestHeight() != 800 ||
            !waitForSwap([&] { return probe->ready.load(); }, 5000))
            qFatal("Timed out waiting for initial JP24 selection");
        auto pt = screen->mapToScene(screen->mapFromGuestUv(800. / 1279, 160. / 799)).toPoint();
        QTest::mouseClick(window, Qt::LeftButton, {}, pt, 80);
        if (!probe->sent)
            qFatal("Selection pointer not dispatched");
        bool ok = waitForSwap([&] { return probe->elapsed >= 0; }, 8000);
        QJsonObject result{{"vnc_pointer_to_swap_ms",
                            ok ? QJsonValue(probe->elapsed.load() / 1000.) : QJsonValue::Null},
                           {"timeout", !ok}};
        QFile output(run["directory"].toString() + "/selection.json");
        if (!output.open(QIODevice::WriteOnly))
            return 1;
        output.write(QJsonDocument(result).toJson());
        qInfo() << result;
        device.control(false);
        return ok ? 0 : 1;
    }
    if (ownership) {
        auto cli = QCoreApplication::applicationDirPath() + "/../qengine";
        auto compete = [&](bool busy) {
            QProcess process;
            process.start(cli, {"--json", "tap", device.runInfo()["id"].toString(), "20", "20"});
            if (!process.waitForFinished(5000))
                qFatal("CLI tap timed out");
            auto reply = QJsonDocument::fromJson(process.readAllStandardOutput()).object();
            if (busy ? reply["error"] != "input_busy" : !reply["released"].toBool())
                qFatal("Unexpected CLI writer result");
        };
        auto tap = [&] {
            auto pt = screen->mapToScene(screen->mapFromGuestUv(.5, .5)).toPoint();
            QTest::mousePress(window, Qt::LeftButton, {}, pt);
            if (!screen->pointerDown())
                qFatal("LCD press missed");
            QTest::mouseRelease(window, Qt::LeftButton, {}, pt);
            if (screen->pointerDown())
                qFatal("LCD release missed");
        };
        for (int i : {2, 3}) {
            attach(argv[i]);
            if (!window->property("panelMode").toBool() ||
                device.property("panel").toMap()["name"] !=
                    (i == 2 ? "MPC Live III" : "Mixstream Pro+") ||
                !device.runInfo().contains("midi") ||
                device.runInfo()["product"] != (i == 2 ? "ACVG" : "NH08S"))
                qFatal("Expected MIDI-capable ACVG and NH08S");
            tap();
            compete(true);
            device.control(false);
            compete(false);
        }
        attach(argv[3]);
        // A private fake session accepts QMP but never greets the poller.
        QTemporaryDir rt("/tmp/qengine-poll-XXXXXX");
        QString uuid = QUuid::createUuid().toString(QUuid::WithoutBraces);
        QDir dir("build/runs/" + uuid);
        QLocalServer stalled;
        if (!rt.isValid() || !stalled.listen(rt.path() + "/qmp") || !QDir().mkpath(dir.path()))
            qFatal("Cannot create polling fixture");
        QSaveFile file(dir.filePath("run.json"));
        if (!file.open(QIODevice::WriteOnly))
            qFatal("Cannot open polling fixture");
        file.write(QJsonDocument(QJsonObject{{"id", uuid}, {"runtime", rt.path()}}).toJson());
        if (!file.commit())
            qFatal("Cannot publish polling fixture");
        QElapsedTimer gap;
        gap.start();
        QTimer heartbeat;
        qint64 longest = 0;
        QObject::connect(&heartbeat, &QTimer::timeout, [&] { longest = qMax(longest, gap.restart()); });
        heartbeat.start(25);
        bool accepted = QTest::qWaitFor([&] { return stalled.hasPendingConnections(); }, 5000);
        dir.removeRecursively();
        if (!accepted)
            qFatal("Refresh did not query stalled QMP");
        tap();
        attach(argv[4]);
        heartbeat.stop();
        if (longest > 1000 || device.runInfo()["product"] != "JP24")
            qFatal("Refresh blocked the GUI or rebound a stale run");
        tap();
        compete(true);
        device.control(false);
        qInfo() << "Ownership and polling passed, longest GUI tick (ms)" << longest;
        return 0;
    }
    auto drag = [&](QString name, int direction = 1) {
        auto target = item(name);
        auto at = target->mapToScene(QPointF(target->width() * .8, target->height() * .5)).toPoint();
        QTest::mousePress(window, Qt::LeftButton, {}, at);
        for (int i = 1; i <= 30; i++) {
            QTest::mouseMove(window, at + QPoint(-i, direction * i * 2));
            QTest::qWait(16);
        }
        if (!target->property("held").toBool())
            qFatal("Missed drag");
    };
    if (playOnly) {
        window->setProperty("screenOnly", false);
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
        // JP24 blinks Play while paused. During its bright phase Engine can
        // keep the same colour without sending a new MIDI message on resume.
        if (QByteArray(argv[4]) != "pause" &&
            !QTest::qWaitFor(
                [&] {
                    return !button->property("lit").toBool() ||
                           button->property("light").value<QColor>().value() < 240;
                },
                3000))
            qFatal("Paused Play lamp did not dim");
        auto position = button->mapToScene(button->boundingRect().center()).toPoint();
        QTest::mousePress(window, Qt::LeftButton, {}, position);
        if (!button->property("held").toBool())
            qFatal("Play press missed");
        QTest::qWait(120);
        QTest::mouseRelease(window, Qt::LeftButton, {}, position);
        QTest::qWait(1800);
        qInfo() << control << button->property("lit") << button->property("light")
                << device.diagnostics();
        bool ok = device.writing() && (QByteArray(argv[4]) == "pause" ||
                                       (button->property("lit").toBool() && device.feedbackMs() >= 0));
        if (ok && QByteArray(argv[4]) == "mix") {
            // Scratching a playing deck intentionally changes pitch. Measure
            // the jog during playback, then let it settle before starting the
            // uninterrupted tone check. Channels 3 and 4 remain unloaded.
            auto folder = device.runInfo()["directory"].toString() + "/";
            auto jog = item("deck1.jog");
            auto turn = jog->property("turns").toDouble();
            auto idle = std::clock();
            QTest::qWait(2000);
            auto idleCpu = double(std::clock() - idle) / CLOCKS_PER_SEC;
            swaps = 0;
            QElapsedTimer motion;
            motion.start();
            auto activeCpu = std::clock();
            drag("deck1.jog");
            QTest::mouseRelease(window, Qt::LeftButton);
            auto jogTime = motion.elapsed();
            auto jogCpu = double(std::clock() - activeCpu) / CLOCKS_PER_SEC;
            int jogFrames = swaps.load();
            if (jog->property("turns").toDouble() == turn || jog->property("held").toBool() ||
                !jogFrames)
                qFatal("Jog did not turn and release");
            QTest::qWait(5000);
            auto initial = screen->uploadStats();
            auto updates = device.rfb().updates.load();
            swaps = 0;
            QElapsedTimer timer;
            timer.start();
            auto cpu = std::clock();
            if (!QFile(folder + "mix.ready").open(QIODevice::WriteOnly))
                return 1;
            int gestures = 0;
            auto lastSwap = 0;
            qint64 progress = 0;
            auto lastUpdate = updates;
            while (!QFile::exists(folder + "mix.done") && timer.elapsed() < 85000) {
                const auto elapsed = timer.elapsed();
                if (elapsed >= 5000 + gestures * 14000 && gestures < 4) {
                    auto start = timer.elapsed();
                    int frames = swaps.load();
                    for (auto name : {"ch3.volume", "ch4.volume"}) {
                        auto target = item(name);
                        drag(name, gestures % 2 ? -1 : 1);
                        auto end = target->property("value").toDouble();
                        QTest::mouseRelease(window, Qt::LeftButton);
                        if (std::abs(end - .5) < .25 || target->property("held").toBool())
                            qFatal("No motion or stuck control: %s (%f)", name, end);
                    }
                    qInfo() << "Gesture ms" << timer.elapsed() - start << "swaps"
                            << swaps.load() - frames;
                    ++gestures;
                }
                QTest::qWait(1000);
                if (!device.writing() || device.runInfo()["id"] != id)
                    return 1;
                if (swaps.load() != lastSwap && device.rfb().updates.load() != lastUpdate) {
                    progress = timer.elapsed();
                    lastSwap = swaps.load();
                    lastUpdate = device.rfb().updates.load();
                }
                if (timer.elapsed() - progress > 8000)
                    qFatal("Desktop frame stream stalled");
            }
            auto stats = screen->uploadStats();
            QJsonObject summary{{"milliseconds", timer.elapsed()},
                                {"cpu_seconds", double(std::clock() - cpu) / CLOCKS_PER_SEC},
                                {"vnc_updates", qint64(device.rfb().updates.load() - updates)},
                                {"swaps", swaps.load()},
                                {"copies", qint64(stats.stagingCopies - initial.stagingCopies)},
                                {"bytes", qint64(stats.pixelsUploaded - initial.pixelsUploaded) * 4},
                                {"rss_bytes", residentBytes()},
                                {"idle_2s_cpu_seconds", idleCpu},
                                {"jog_cpu_seconds", jogCpu},
                                {"jog_swaps", jogFrames},
                                {"jog_ms", jogTime},
                                {"midi_play_lamp_ms", device.feedbackMs()},
                                {"gestures", gestures}};
            QFile results(folder + "desktop.json");
            if (!results.open(QIODevice::WriteOnly))
                return 1;
            results.write(QJsonDocument(summary).toJson());
            qInfo() << summary;
            window->grabWindow().save(folder + "desktop.png");
            ok = QFile::exists(folder + "mix.done") && gestures == 4 && timer.elapsed() >= 60000 &&
                 lastSwap > 0 && lastUpdate > updates;
        }
        device.control(false);
        return ok ? 0 : 1;
    }
    if (QByteArray(argv[1]) == "--lcd" || QByteArray(argv[1]) == "--pinch") {
        attach(argv[2]);
        if (!device.runInfo().contains("touch"))
            qFatal("No guest contact socket");
        window->setProperty("screenOnly", true);
        QTest::qWait(250);
        auto at = [&](double u) { return screen->mapToScene(screen->mapFromGuestUv(u, .48)).toPoint(); };
        auto touch = QTest::touchEvent(window, QTest::createTouchDevice(), false);
        touch.press(11, at(.16)).commit();
        QTest::qWait(120);
        touch.stationary(11).press(12, at(.84)).commit();
        QTest::qWait(120);
        double distance = .34;
        if (QByteArray(argv[1]) == "--pinch") {
            for (int i = 1; i <= 20; ++i) {
                distance -= .012;
                touch.move(11, at(.5 - distance)).move(12, at(.5 + distance)).commit();
                QTest::qWait(35);
            }
        }
        touch.release(12, at(.5 + distance)).stationary(11).commit();
        QTest::qWait(120);
        if (!screen->pointerDown())
            qFatal("Secondary release lifted the primary");
        touch.release(11, at(.5 - distance)).commit();
        QTest::qWait(120);
        if (screen->pointerDown())
            qFatal("Stuck LCD contact");
        device.control(false);
        return 0;
    }
    attach(argv[1]);
    window->resize(1240, 820);
    QTest::qWait(300);
    window->grabWindow().save("build/live.png");
    auto contacts = [&] {
        qInfo() << "Window active" << window->isActive();
        auto panel = QTest::createTouchDevice();
        auto touch = QTest::touchEvent(window, panel, false);
        auto commit = [&](auto &points) {
            points.commit();
            QTest::qWait(45);
        };
        auto pos = [&](QString id) {
            auto target = item(id);
            return target->mapToScene(target->boundingRect().center()).toPoint();
        };
        auto held = [&](QString id) { return item(id)->property("held").toBool(); };
        auto value = [&](QString id) { return item(id)->property("value").toDouble(); };
        auto left = pos("deck1.pitch"), right = pos("deck2.pitch");
        commit(touch.press(1, left).press(2, right));
        commit(touch.move(1, left - QPoint(0, 23)).move(2, right + QPoint(0, 23)));
        if (value("deck1.pitch") <= .5 || value("deck2.pitch") >= .5)
            qFatal("Two independent faders failed");
        commit(touch.release(1, right).stationary(2));
        if (held("deck1.pitch") || !held("deck2.pitch"))
            qFatal("Released the other fader");
        commit(touch.release(2, right));

        auto shift = pos("deck1.shift"), pad = pos("deck1.pad1");
        commit(touch.press(3, shift));
        commit(touch.stationary(3).press(4, pad));
        if (!held("deck1.shift") || !held("deck1.pad1"))
            qFatal("Missing Shift or pad");
        commit(touch.move(3, pad).release(4, pad));
        if (!held("deck1.shift") || held("deck1.pad1"))
            qFatal("Contact changed controls");
        commit(touch.release(3, pad));

        auto jog = pos("deck1.jog"), cross = pos("crossfader");
        commit(touch.press(5, jog + QPoint(45, 0)).press(6, cross));
        commit(touch.move(5, jog + QPoint(0, 45)).move(6, cross + QPoint(12, 0)));
        if (!held("deck1.jog") || value("crossfader") <= .5 ||
            !item("deck1.jog")->property("turns").toDouble())
            qFatal("Jog and crossfader failed");
        QTouchEvent cancel(QEvent::TouchCancel, panel);
        QCoreApplication::sendEvent(window, &cancel);
        if (held("deck1.jog") || held("crossfader"))
            qFatal("Touch cancel failed");

        auto knob = pos("phones.level"), lcd = pos("lcd");
        auto initial = value("phones.level");
        QSignalSpy sent(screen, &GuestScreenItem::guestPointerSent);
        QTest::mousePress(window, Qt::LeftButton, {}, shift);
        commit(touch.press(7, knob).press(8, lcd));
        commit(touch.move(7, knob + QPoint(0, 25)).stationary(8));
        if (!screen->pointerDown() || !held("deck1.shift") || value("phones.level") >= initial)
            qFatal("Mouse, knob and LCD failed");
        commit(touch.stationary(7).release(8, lcd));
        if (screen->pointerDown() || !held("phones.level") || sent.count() != 2)
            qFatal("Duplicate or lost LCD tap");
        QTest::mouseRelease(window, Qt::LeftButton, {}, shift);
        commit(touch.release(7, knob));
        if (held("phones.level") || held("deck1.shift"))
            qFatal("Stuck mouse or knob");
        // A platform may replay an accepted touch as a compatibility
        // mouse click after the last finger is already up.
        auto mouse = [&](QEvent::Type type) {
            QMouseEvent event(type, lcd, lcd, window->mapToGlobal(lcd), Qt::LeftButton,
                              type == QEvent::MouseButtonPress ? Qt::LeftButton : Qt::NoButton, {},
                              Qt::MouseEventSynthesizedBySystem);
            QCoreApplication::sendEvent(window, &event);
        };
        mouse(QEvent::MouseButtonPress);
        mouse(QEvent::MouseButtonRelease);
        if (sent.count() != 2)
            qFatal("Synthetic mouse duplicated a touchscreen tap");

        commit(touch.press(13, shift));
        commit(touch.stationary(13).press(14, shift));
        commit(touch.release(13, shift).stationary(14));
        commit(touch.move(14, pad));
        if (held("deck1.shift") || held("deck1.pad1"))
            qFatal("Second contact stole an occupied control");
        commit(touch.release(14, pad));

        QTest::mouseClick(window, Qt::RightButton, {}, pos("deck2.shift"));
        if (!held("deck2.shift") || !device.diagnostics().contains("> 95 5d 7f"))
            qFatal("Missed Shift latch");
        QTest::keyClick(window, Qt::Key_Escape);
        if (held("deck2.shift") || !device.diagnostics().contains("> 85 5d 00"))
            qFatal("Escape did not release Shift");
        QTest::mouseClick(window, Qt::RightButton, {}, pos("deck2.shift"));
        commit(touch.press(9, shift).press(10, pad));
        QQuickWindow other;
        other.resize(80, 80);
        other.show();
        other.requestActivate();
        if (!QTest::qWaitFor(
                [&] {
                    return !window->isActive() && !held("deck1.shift") && !held("deck1.pad1") &&
                           !held("deck2.shift");
                },
                2000))
            qFatal("Touch focus loss failed");
        other.hide();
        window->requestActivate();
        commit(touch.release(9, shift).release(10, pad));
        qInfo() << "Contact checks passed";
    };
    contacts();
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
    QQuickWindow other;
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
    QPointer<QQuickItem> oldJog = item("deck1.jog");
    attach(argv[2]);
    if (oldJog && oldJog->property("held").toBool())
        qFatal("Held after switch");
    QTest::mouseRelease(window, Qt::LeftButton);
    QTest::qWait(500);
    auto pad = device.runInfo()["product"] == "ACVG" ? item("pad1") : nullptr;
    if (pad)
        latchPad(pad);
    device.control(false);
    if (pad && pad->property("held").toBool())
        qFatal("Pad still latched after giving up control");
    qInfo() << "Desktop check passed";
}
