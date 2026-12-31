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
    Q_PROPERTY(QVariantMap panel MEMBER panel CONSTANT)
    Q_PROPERTY(bool writing READ writing NOTIFY changed)
    Q_PROPERTY(bool connected MEMBER connected NOTIFY screenStateChanged)
    Q_PROPERTY(bool busy MEMBER busy NOTIFY changed)
    Q_PROPERTY(QString message MEMBER message NOTIFY changed)
    Q_PROPERTY(QString diagnostics READ diagnostics NOTIFY statsChanged)
    Q_PROPERTY(bool haptics MEMBER haptics)
    Q_PROPERTY(bool hostAudio MEMBER hostAudio)
    Q_PROPERTY(bool useGl MEMBER useGl)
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
    Q_INVOKABLE void select(QString name);
    Q_INVOKABLE void power(bool restart);
    Q_INVOKABLE void control(bool take);
    Q_INVOKABLE void release();
    Q_INVOKABLE void note(QString id, bool down);
    Q_INVOKABLE void move(QString id, double value);
    Q_INVOKABLE void pulse();
    Q_INVOKABLE void media(QUrl file);
    Q_INVOKABLE QString console() const;
    bool pointer(bool down);
    void contact(int slot, double u, double v, bool down);
  signals:
    void changed();
    void instanceChanged();
    void screenFrameDirty();
    void screenStateChanged();
    void releaseInputsRequested();
    void level(int channel, int address, int value);
    void lamp(int channel, int address, QString color, bool lit);
    void statsChanged();

  private:
    bool usesPanel() const { return current["product"] == "JP24" && current.contains("midi"); }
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
    void fail(QString error);
    QEngine::Host host;
    Layout layout;
    QVariantList instances;
    QVariantMap panel;
    QString selected, message;
    bool hostAudio = true, useGl = false;
    bool busy = false, connected = false, haptics = true;
    QJsonObject current;
    quint64 generation = 0;
    RfbClient viewer;
    std::unique_ptr<QEngine::Writer> writer;
    QTcpSocket midi;
    QLocalSocket touch;
    QByteArray pending;
    QSet<QString> held;
    QStringList log;
    QElapsedTimer play;
    int playChannel = -1, playNote = -1;
    qint64 latency = -1;
    QTimer poll;
    QFutureWatcher<QString> action;
};
