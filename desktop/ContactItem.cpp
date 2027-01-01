#include "ContactItem.hpp"
#include <QMouseEvent>
#include <QTouchEvent>

ContactItem::ContactItem(QQuickItem *parent) : QQuickItem(parent) {
    setAcceptedMouseButtons(Qt::LeftButton);
    setAcceptTouchEvents(true);
    connect(this, &QQuickItem::enabledChanged, this, [this] {
        if (!isEnabled())
            cancelContacts();
    });
    connect(this, &QQuickItem::visibleChanged, this, [this] {
        if (!isVisible())
            cancelContacts();
    });
}

void ContactItem::finish(int slot, bool canceled) {
    auto owner = owners[slot];
    owners[slot] = {};
    if (owner.device)
        emit ended(slot, owner.position, canceled);
}
void ContactItem::cancelContacts() {
    for (int i = capacity - 1; i >= 0; --i)
        finish(i, true);
}

void ContactItem::updateContact(const QPointingDevice *device, int id, QPointF p,
                                QEventPoint::State state) {
    int free = -1;
    for (int i = 0; i < capacity; ++i) {
        auto &owner = owners[i];
        if (!owner.device && free < 0)
            free = i;
        if (owner.device != device || owner.id != id)
            continue;
        owner.position = p;
        if (state == QEventPoint::Released)
            finish(i, false);
        else if (state == QEventPoint::Updated)
            emit dragged(i, p);
        return;
    }
    // Extra fingers on an occupied control never take over mid-gesture.
    if (free >= 0 && state == QEventPoint::Pressed && contains(p)) {
        owners[free] = {device, id, p};
        emit began(free, p);
    }
}

void ContactItem::touchEvent(QTouchEvent *e) {
    e->accept();
    if (e->type() == QEvent::TouchCancel) {
        touchUngrabEvent();
        return;
    }
    for (const auto &p : e->points())
        updateContact(e->pointingDevice(), p.id(), p.position(), p.state());
}
void ContactItem::touchUngrabEvent() {
    for (int i = capacity - 1; i >= 0; --i)
        if (owners[i].device && owners[i].id != -1)
            finish(i, true);
}
void ContactItem::mousePressEvent(QMouseEvent *e) {
    e->accept();
    if (e->source() == Qt::MouseEventNotSynthesized && e->button() == Qt::LeftButton)
        updateContact(e->pointingDevice(), -1, e->position(), QEventPoint::Pressed);
}
void ContactItem::mouseMoveEvent(QMouseEvent *e) {
    if (e->source() == Qt::MouseEventNotSynthesized) {
        updateContact(e->pointingDevice(), -1, e->position(), QEventPoint::Updated);
        if (owners[0].id == -1)
            emit mouseDragged(e->position());
    }
}
void ContactItem::slideTo(ContactItem *target) {
    const auto owner = owners[0];
    if (owner.id != -1 || !target || !target->isEnabled() || !target->isVisible() ||
        target->owners[0].device)
        return;
    auto p = mapToItem(target, owner.position);
    if (!target->contains(p))
        return;
    // Engine needs Play down while Cue is still held. Transfer the grab
    // last so Qt's ungrab callback can't release Cue before that press.
    target->updateContact(owner.device, -1, p, QEventPoint::Pressed);
    finish(0, false);
    target->grabMouse();
}
void ContactItem::mouseReleaseEvent(QMouseEvent *e) {
    if (e->source() == Qt::MouseEventNotSynthesized && e->button() == Qt::LeftButton)
        updateContact(e->pointingDevice(), -1, e->position(), QEventPoint::Released);
}
void ContactItem::mouseUngrabEvent() {
    for (int i = 0; i < capacity; ++i)
        if (owners[i].id == -1)
            finish(i, true);
}
