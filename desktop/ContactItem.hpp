#pragma once
#include <QQuickItem>
#include <array>

// Qt Quick grabs each pressed point for its item. Keep the identity too:
// a later event can reorder points, omit a stationary finger or reuse an ID.
class ContactItem : public QQuickItem {
    Q_OBJECT
  public:
    explicit ContactItem(QQuickItem *parent = nullptr);
    Q_INVOKABLE void cancelContacts();
    Q_INVOKABLE void slideTo(ContactItem *target);

  signals:
    void began(int slot, QPointF position);
    void dragged(int slot, QPointF position);
    void mouseDragged(QPointF position);
    void ended(int slot, QPointF position, bool canceled);

  protected:
    int capacity = 1;
    void touchEvent(QTouchEvent *) override;
    void touchUngrabEvent() override;
    void mousePressEvent(QMouseEvent *) override;
    void mouseMoveEvent(QMouseEvent *) override;
    void mouseReleaseEvent(QMouseEvent *) override;
    void mouseUngrabEvent() override;

  private:
    struct Owner {
        const QPointingDevice *device = nullptr;
        int id = 0;
        QPointF position;
    };
    std::array<Owner, 10> owners{};
    void updateContact(const QPointingDevice *, int, QPointF, QEventPoint::State);
    void finish(int slot, bool canceled);
};
