#pragma once
#include "Layout.hpp"
#include "RfbClient.hpp"
#include <QLocalSocket>
#include <QTcpSocket>
#include <QtCore>

class DeviceController : public QObject {
    Q_OBJECT
    Q_PROPERTY(QVariantList instances MEMBER instances NOTIFY changed)
    Q_PROPERTY(QString selected MEMBER selected NOTIFY changed)
    Q_PROPERTY(QVariantMap run READ runInfo NOTIFY changed)
    Q_PROPERTY(QVariantMap panel MEMBER panel NOTIFY panelChanged)
    Q_PROPERTY(QStringList layouts MEMBER layouts CONSTANT)
    Q_PROPERTY(QString preview MEMBER preview NOTIFY changed)
    Q_PROPERTY(QVariantList products MEMBER products CONSTANT)
    Q_PROPERTY(QString buildName MEMBER buildName NOTIFY changed)
    Q_PROPERTY(QString buildLog MEMBER buildLog NOTIFY logChanged)
    Q_PROPERTY(bool cancelling MEMBER cancelling NOTIFY changed)
    Q_PROPERTY(QVariantMap accelerators MEMBER accelerators NOTIFY acceleratorsChanged)
    Q_PROPERTY(bool autoControl MEMBER autoControl NOTIFY preferencesChanged)
    Q_PROPERTY(QString accelerator MEMBER accelerator NOTIFY preferencesChanged)
    Q_PROPERTY(bool writing READ writing NOTIFY changed)
    Q_PROPERTY(bool connected MEMBER connected NOTIFY screenStateChanged)
    Q_PROPERTY(bool busy MEMBER busy NOTIFY changed)
    Q_PROPERTY(QString message MEMBER message NOTIFY changed)
    Q_PROPERTY(QString diagnostics READ diagnostics NOTIFY statsChanged)
    Q_PROPERTY(bool haptics MEMBER haptics NOTIFY preferencesChanged)
    Q_PROPERTY(bool hostAudio MEMBER hostAudio NOTIFY preferencesChanged)
    Q_PROPERTY(bool useGl MEMBER useGl NOTIFY preferencesChanged)
  public:
    explicit DeviceController(QString root);
    ~DeviceController();
    RfbClient &rfb() { return viewer; }
    bool writing() const {
        return writer && connected && (!usesPanel() || midi.state() == QTcpSocket::ConnectedState);
    }
    QVariantMap runInfo() const { return current.toVariantMap(); }
    qint64 feedbackMs() const { return latency; }
    QString diagnostics() const;
    Q_INVOKABLE QString localPath(QUrl file) const { return file.toLocalFile(); }
    Q_INVOKABLE void showLayout(QString name);
    Q_INVOKABLE void build(QVariantMap options, bool existing);
    Q_INVOKABLE void cancelBuild();
    Q_INVOKABLE void remove(QString name);
    Q_INVOKABLE void reveal(QString name);
    Q_INVOKABLE void copySsh(int port);
    Q_INVOKABLE void select(QString name);
    Q_INVOKABLE void power(bool restart);
    Q_INVOKABLE void control(bool take);
    Q_INVOKABLE void release(bool includeLocks = false);
    Q_INVOKABLE void note(QString id, bool down);
    Q_INVOKABLE void pad(QString id, int quarter, double x, double y);
    Q_INVOKABLE void touchEncoder(QString id, bool down);
    Q_INVOKABLE void move(QString id, double value);
    Q_INVOKABLE double position(QString id, double fallback) const;
    Q_INVOKABLE void pulse();
    Q_INVOKABLE void media(QUrl file);
    Q_INVOKABLE QString console() const;
    Q_INVOKABLE QString sendConsoleLine(QString line);
    Q_INVOKABLE void closeConsole();
    bool pointer(bool down);
    void contact(int slot, double u, double v, bool down);
  signals:
    void changed();
    void panelChanged();
    void preferencesChanged();
    void acceleratorsChanged();
    void logChanged();
    void instanceChanged();
    void screenFrameDirty();
    void screenStateChanged();
    void releaseInputsRequested(bool includeLocks);
    void level(int channel, int address, int value);
    void lamp(int channel, int address, QString color, bool lit);
    void statsChanged();

  private:
    bool usesPanel() const { return mapped && current.contains("midi"); }
    struct Snapshot {
        QJsonArray runs, list;
        QString error;
        quint64 epoch;
    };
    QFutureWatcher<Snapshot> scan;
    bool scanning = false;
    void refresh();
    void applySnapshot();
    void detach();
    void bind(QJsonObject run);
    void receive();
    void send(int status, int key, int value);
    void pressNote(QString id, int channel, int key);
    void releaseNote(QString id);
    void fail(QString error);
    QEngine::Host host;
    void loadPanel(QString name);
    LayoutCatalog catalog;
    bool mapped = false;
    Layout layout;
    QStringList layouts;
    QVariantList products;
    QString preview, accelerator, buildName, buildLog, removing;
    std::atomic_bool cancelRequested{false};
    bool cancelling = false;
    QVariantList instances;
    QVariantMap panel;
    QString selected, message;
    QVariantMap accelerators;
    bool hostAudio = true, useGl = true, autoControl = true;
    bool busy = false, connected = false, haptics = true;
    QJsonObject current;
    QHash<QString, QHash<QString, double>> positions;
    quint64 generation = 0;
    RfbClient viewer;
    std::unique_ptr<QEngine::Writer> writer;
    QTcpSocket midi;
    QLocalSocket touch, serial;
    QFile serialLock;
    QByteArray serialTail;
    QByteArray pending;
    QHash<QString, QPair<int, int>> held;
    QSet<int> splitChannels;
    QStringList log;
    QHash<int, bool> brightPlay;
    QElapsedTimer play;
    int playChannel = -1, playNote = -1;
    qint64 latency = -1;
    QTimer poll;
    QFutureWatcher<QString> action;
};
