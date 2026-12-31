#include "GuestScreenItem.hpp"
#include "DeviceController.hpp"

#include <QMouseEvent>
#include <QQuickWindow>
#include <QSGSimpleTextureNode>
#include <QSGTexture>
#include <QTouchEvent>

#if QENGINE_HAVE_QRHI
#include <rhi/qrhi.h>
#endif

#include <algorithm>
#include <cstring>
#include <memory>

namespace {

#if QENGINE_HAVE_QRHI
// Persistent QRhiTexture-backed QSGTexture that uploads only the dirty
// sub-rectangle in commitTextureOperations() on OpenGL, Vulkan, and Metal.
class DirtyRhiTexture : public QSGTexture {
  public:
    DirtyRhiTexture() {
        setFiltering(QSGTexture::Linear);
        setHorizontalWrapMode(QSGTexture::ClampToEdge);
        setVerticalWrapMode(QSGTexture::ClampToEdge);
    }

    ~DirtyRhiTexture() override = default;

    void queueDirty(const RfbClient::DirtyRegion &region) {
        if (region.fbWidth != size_.width() || region.fbHeight != size_.height()) {
            size_ = QSize(region.fbWidth, region.fbHeight);
            recreate_ = true;
        }
        pendingRect_ = QRect(region.x, region.y, region.w, region.h);
        pendingBytes_ = region.pixels;
        hasPending_ = true;
    }

    bool needsFullFrame() const { return !rhiTex_ || recreate_; }

    qint64 comparisonKey() const override { return qint64(reinterpret_cast<intptr_t>(rhiTex_.get())); }

    QRhiTexture *rhiTexture() const override { return rhiTex_.get(); }
    QSize textureSize() const override { return size_; }
    bool hasAlphaChannel() const override { return false; }
    bool hasMipmaps() const override { return false; }

    void commitTextureOperations(QRhi *rhi, QRhiResourceUpdateBatch *resourceUpdates) override {
        if (!rhi || !resourceUpdates || size_.isEmpty()) {
            return;
        }
        if (recreate_ || !rhiTex_) {
            rhiTex_.reset(rhi->newTexture(QRhiTexture::RGBA8, size_, 1, {}));
            if (!rhiTex_ || !rhiTex_->create()) {
                rhiTex_.reset();
                return;
            }
            recreate_ = false;
        }
        if (!hasPending_ || pendingRect_.isEmpty() || pendingBytes_.empty()) {
            return;
        }

        const QByteArray bytes(reinterpret_cast<const char *>(pendingBytes_.data()),
                               qsizetype(pendingBytes_.size()));
        QRhiTextureSubresourceUploadDescription sub(bytes);
        sub.setSourceSize(pendingRect_.size());
        sub.setDestinationTopLeft(pendingRect_.topLeft());
        resourceUpdates->uploadTexture(rhiTex_.get(), QRhiTextureUploadDescription({{0, 0, sub}}));
        hasPending_ = false;
    }

  private:
    std::unique_ptr<QRhiTexture> rhiTex_;
    QSize size_;
    QRect pendingRect_;
    std::vector<uint8_t> pendingBytes_;
    bool hasPending_ = false;
    bool recreate_ = true;
};
#endif

// Node holding either the persistent RHI dirty-rect texture or a persistent
// QImage-backed texture for Qt Quick's software renderer.
class GuestScreenNode : public QSGSimpleTextureNode {
  public:
    ~GuestScreenNode() override {
        delete fallbackTexture_;
#if QENGINE_HAVE_QRHI
        delete rhiTexture_;
#endif
    }

#if QENGINE_HAVE_QRHI
    DirtyRhiTexture *rhiTexture_ = nullptr;
#endif
    QSGTexture *fallbackTexture_ = nullptr;
    QImage fallbackImage_;
    int texWidth_ = 0;
    int texHeight_ = 0;
};

} // namespace

GuestScreenItem::GuestScreenItem(QQuickItem *parent) : QQuickItem(parent) {
    setFlag(ItemHasContents, true);
    setAcceptedMouseButtons(Qt::LeftButton);
    setAcceptTouchEvents(true);
    setClip(true);
}

GuestScreenItem::~GuestScreenItem() = default;

QObject *GuestScreenItem::controller() const { return controller_; }

void GuestScreenItem::setController(QObject *obj) {
    auto *next = qobject_cast<DeviceController *>(obj);
    if (controller_ == next) {
        return;
    }
    if (controller_) {
        disconnect(controller_, nullptr, this, nullptr);
    }
    controller_ = next;
    if (controller_) {
        connect(controller_, &DeviceController::screenFrameDirty, this, &QQuickItem::update,
                Qt::QueuedConnection);
        connect(controller_, &DeviceController::screenStateChanged, this, &QQuickItem::update,
                Qt::QueuedConnection);
        connect(controller_, &DeviceController::releaseInputsRequested, this,
                &GuestScreenItem::releasePointer);
    }
    emit controllerChanged();
    update();
}

GuestScreenItem::UploadStats GuestScreenItem::uploadStats() const {
    std::lock_guard lock(statsMutex_);
    return uploadStats_;
}

QRectF GuestScreenItem::computeContentRect() const {
    const double iw = width();
    const double ih = height();
    if (iw <= 0.0 || ih <= 0.0) {
        return {};
    }
    const double gw = guestWidth_ > 0 ? double(guestWidth_) : 1280.0;
    const double gh = guestHeight_ > 0 ? double(guestHeight_) : 800.0;
    const double scale = std::min(iw / gw, ih / gh);
    const double w = gw * scale;
    const double h = gh * scale;
    return QRectF((iw - w) * 0.5, (ih - h) * 0.5, w, h);
}

QPointF GuestScreenItem::mapToGuestUv(double itemX, double itemY) const {
    const QRectF r = computeContentRect();
    if (r.width() <= 0.0 || r.height() <= 0.0) {
        return QPointF(-1.0, -1.0);
    }
    if (!r.contains(QPointF(itemX, itemY))) {
        return QPointF(-1.0, -1.0);
    }
    const double u = std::clamp((itemX - r.left()) / r.width(), 0.0, 1.0);
    const double v = std::clamp((itemY - r.top()) / r.height(), 0.0, 1.0);
    return QPointF(u, v);
}

QPointF GuestScreenItem::mapFromGuestUv(double u, double v) const {
    const QRectF r = computeContentRect();
    return QPointF(r.left() + std::clamp(u, 0.0, 1.0) * r.width(),
                   r.top() + std::clamp(v, 0.0, 1.0) * r.height());
}

void GuestScreenItem::geometryChange(const QRectF &newGeometry, const QRectF &oldGeometry) {
    QQuickItem::geometryChange(newGeometry, oldGeometry);
    emit contentRectChanged();
    update();
}

void GuestScreenItem::handlePointerAt(const QPointF &itemPos, bool down) {
    if (!controller_ || !controller_->writing()) {
        return;
    }
    const QRectF r = computeContentRect();
    if (r.width() <= 0.0 || r.height() <= 0.0) {
        return;
    }
    const double u = std::clamp((itemPos.x() - r.left()) / r.width(), 0.0, 1.0);
    const double v = std::clamp((itemPos.y() - r.top()) / r.height(), 0.0, 1.0);
    if (down && !pointerDown_ && !controller_->pointer(true))
        return;
    const auto [gx, gy] = controller_->rfb().sendPointer(u, v, down);
    if (pointerDown_ != down) {
        pointerDown_ = down;
        if (!down)
            controller_->pointer(false);
        emit pointerDownChanged();
    }
    if (gx >= 0 && gy >= 0) {
        const QPoint pt(gx, gy);
        if (lastGuestPoint_ != pt) {
            lastGuestPoint_ = pt;
            emit lastGuestPointChanged();
        }
        emit guestPointerSent(gx, gy, down);
    }
}

void GuestScreenItem::releasePointer() {
    if (controller_) {
        controller_->rfb().releasePointer();
    }
    if (pointerDown_) {
        pointerDown_ = false;
        if (controller_)
            controller_->pointer(false);
        emit pointerDownChanged();
        if (lastGuestPoint_.x() >= 0) {
            emit guestPointerSent(lastGuestPoint_.x(), lastGuestPoint_.y(), false);
        }
    }
}

void GuestScreenItem::mousePressEvent(QMouseEvent *event) {
    if (event->button() != Qt::LeftButton) {
        event->ignore();
        return;
    }
    if (mapToGuestUv(event->position().x(), event->position().y()).x() < 0.0) {
        event->ignore();
        return;
    }
    event->accept();
    handlePointerAt(event->position(), true);
}

void GuestScreenItem::mouseMoveEvent(QMouseEvent *event) {
    if (!pointerDown_) {
        event->ignore();
        return;
    }
    event->accept();
    handlePointerAt(event->position(), true);
}

void GuestScreenItem::mouseReleaseEvent(QMouseEvent *event) {
    if (event->button() != Qt::LeftButton || !pointerDown_) {
        event->ignore();
        return;
    }
    event->accept();
    handlePointerAt(event->position(), false);
}

void GuestScreenItem::mouseUngrabEvent() { releasePointer(); }

void GuestScreenItem::touchEvent(QTouchEvent *event) {
    const auto &points = event->points();
    if (event->type() == QEvent::TouchCancel) {
        releasePointer();
        return;
    }
    if (points.isEmpty()) {
        releasePointer();
        return;
    }
    const auto &pt = points.first();
    switch (pt.state()) {
    case QEventPoint::Pressed:
        if (!computeContentRect().contains(pt.position()))
            return;
        [[fallthrough]];
    case QEventPoint::Updated:
    case QEventPoint::Stationary:
        if (!pointerDown_ && pt.state() != QEventPoint::Pressed)
            return;
        event->accept();
        handlePointerAt(pt.position(), true);
        break;
    case QEventPoint::Released:
    default:
        if (!pointerDown_)
            return;
        event->accept();
        handlePointerAt(pt.position(), false);
        break;
    }
}

QSGNode *GuestScreenItem::updatePaintNode(QSGNode *oldNode, UpdatePaintNodeData *) {
    if (!controller_ || !controller_->rfb().updates || !window()) {
        delete oldNode;
        return nullptr;
    }

    auto *node = static_cast<GuestScreenNode *>(oldNode);
    const bool useRhi =
#if QENGINE_HAVE_QRHI
        window()->rhi() != nullptr;
#else
        false;
#endif

    const bool needFull = !node || node->texWidth_ <= 0 || node->texHeight_ <= 0
#if QENGINE_HAVE_QRHI
                          || (useRhi && (!node->rhiTexture_ || node->rhiTexture_->needsFullFrame()))
#endif
                          || (!useRhi && !node->fallbackTexture_);

    QElapsedTimer timer;
    timer.start();

    RfbClient::DirtyRegion dirty;
    const bool hasDirty = controller_->rfb().takeDirty(dirty, needFull);

    if (!node) {
        if (!hasDirty) {
            return nullptr;
        }
        node = new GuestScreenNode();
        node->setFiltering(QSGTexture::Linear);
    }

    if (hasDirty) {
        const bool isFull = (dirty.w == dirty.fbWidth && dirty.h == dirty.fbHeight);
        if (dirty.fbWidth != guestWidth_ || dirty.fbHeight != guestHeight_) {
            guestWidth_ = dirty.fbWidth;
            guestHeight_ = dirty.fbHeight;
            QMetaObject::invokeMethod(
                this,
                [this]() {
                    emit guestSizeChanged();
                    emit contentRectChanged();
                },
                Qt::QueuedConnection);
        }
        node->texWidth_ = dirty.fbWidth;
        node->texHeight_ = dirty.fbHeight;

#if QENGINE_HAVE_QRHI
        if (useRhi) {
            if (!node->rhiTexture_) {
                node->rhiTexture_ = new DirtyRhiTexture();
                node->setTexture(node->rhiTexture_);
            }
            // Copy 1 (in takeDirty) packed dirty rect; Copy 2 stages into QByteArray
            // for QRhiResourceUpdateBatch::uploadTexture (only the changed rect).
            node->rhiTexture_->queueDirty(dirty);
            node->markDirty(QSGNode::DirtyMaterial);
        } else
#endif
        {
            if (node->fallbackImage_.width() != dirty.fbWidth ||
                node->fallbackImage_.height() != dirty.fbHeight ||
                node->fallbackImage_.format() != QImage::Format_RGBA8888) {
                node->fallbackImage_ = QImage(dirty.fbWidth, dirty.fbHeight, QImage::Format_RGBA8888);
                node->fallbackImage_.fill(Qt::black);
            }
            const size_t rowBytes = size_t(dirty.w) * 4;
            for (int row = 0; row < dirty.h; ++row) {
                uint8_t *dst = node->fallbackImage_.scanLine(dirty.y + row) + size_t(dirty.x) * 4;
                std::memcpy(dst, dirty.pixels.data() + size_t(row) * rowBytes, rowBytes);
            }
            delete node->fallbackTexture_;
            node->fallbackTexture_ =
                window()->createTextureFromImage(node->fallbackImage_, QQuickWindow::TextureIsOpaque);
            node->setTexture(node->fallbackTexture_);
            node->markDirty(QSGNode::DirtyMaterial);
        }

        const double elapsedMs = double(timer.nsecsElapsed()) / 1e6;
        std::lock_guard lock(statsMutex_);
        if (isFull) {
            uploadStats_.fullUploads += 1;
        } else {
            uploadStats_.partialUploads += 1;
        }
        uploadStats_.pixelsUploaded +=
            useRhi ? uint64_t(dirty.w) * dirty.h : uint64_t(dirty.fbWidth) * dirty.fbHeight;
        uploadStats_.stagingCopies += 2;
        uploadStats_.usedRhiPartialUpload = useRhi;
        uploadStats_.lastUploadMs = elapsedMs;
    }

    node->setRect(computeContentRect());
    return node;
}
