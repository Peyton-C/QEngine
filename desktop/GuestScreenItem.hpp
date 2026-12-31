#pragma once

#include "RfbClient.hpp"

#include <QElapsedTimer>
#include <QImage>
#include <QPointF>
#include <QQuickItem>
#include <QRectF>

#include <atomic>
#include <cstdint>

class DeviceController;

// QQuickItem that displays the guest framebuffer over RFB and uploads only the
// changed pixels into a persistent GPU texture (QRhiTexture when running on an
// RHI backend such as OpenGL, Vulkan or Metal; dirty-row QImage fallback on the
// Qt Quick software backend).
class GuestScreenItem : public QQuickItem {
    Q_OBJECT
    Q_PROPERTY(QObject *controller READ controller WRITE setController NOTIFY controllerChanged)
    Q_PROPERTY(int guestWidth READ guestWidth NOTIFY guestSizeChanged)
    Q_PROPERTY(int guestHeight READ guestHeight NOTIFY guestSizeChanged)
    Q_PROPERTY(QRectF contentRect READ contentRect NOTIFY contentRectChanged)
    Q_PROPERTY(bool pointerDown READ pointerDown NOTIFY pointerDownChanged)
    Q_PROPERTY(QPoint lastGuestPoint READ lastGuestPoint NOTIFY lastGuestPointChanged)

  public:
    explicit GuestScreenItem(QQuickItem *parent = nullptr);
    ~GuestScreenItem() override;

    QObject *controller() const;
    void setController(QObject *controller);

    int guestWidth() const { return guestWidth_; }
    int guestHeight() const { return guestHeight_; }
    QRectF contentRect() const { return computeContentRect(); }
    bool pointerDown() const { return pointerDown_; }
    QPoint lastGuestPoint() const { return lastGuestPoint_; }

    // Maps a point in item coordinates to normalized [0, 1] guest coordinates.
    // Returns (-1, -1) if outside the active display rect.
    Q_INVOKABLE QPointF mapToGuestUv(double itemX, double itemY) const;
    // Returns the item-local center of a guest normalized point (u, v) for testing.
    Q_INVOKABLE QPointF mapFromGuestUv(double u, double v) const;
    Q_INVOKABLE void releasePointer();

    struct UploadStats {
        uint64_t fullUploads = 0;
        uint64_t partialUploads = 0;
        uint64_t pixelsUploaded = 0;
        uint64_t stagingCopies = 0;
        bool usedRhiPartialUpload = false;
        double lastUploadMs = 0.0;
    };
    UploadStats uploadStats() const;

  signals:
    void controllerChanged();
    void guestSizeChanged();
    void contentRectChanged();
    void pointerDownChanged();
    void lastGuestPointChanged();
    void guestPointerSent(int x, int y, bool down);

  protected:
    QSGNode *updatePaintNode(QSGNode *oldNode, UpdatePaintNodeData *data) override;
    void geometryChange(const QRectF &newGeometry, const QRectF &oldGeometry) override;
    void mousePressEvent(QMouseEvent *event) override;
    void mouseMoveEvent(QMouseEvent *event) override;
    void mouseReleaseEvent(QMouseEvent *event) override;
    void mouseUngrabEvent() override;
    void touchEvent(QTouchEvent *event) override;

  private:
    QRectF computeContentRect() const;
    void handlePointerAt(const QPointF &itemPos, bool down);

    DeviceController *controller_ = nullptr;
    int guestWidth_ = 0;
    int guestHeight_ = 0;
    bool pointerDown_ = false;
    QPoint lastGuestPoint_{-1, -1};

    mutable std::mutex statsMutex_;
    UploadStats uploadStats_;
};
