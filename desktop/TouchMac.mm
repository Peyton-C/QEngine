#import <AppKit/AppKit.h>
#include <QGuiApplication>
#include <QMap>
#include <QPointer>
#include <QPointingDevice>
#include <QWindow>
#include <private/qhighdpiscaling_p.h>
#include <qpa/qwindowsysteminterface.h>

using Input = QWindowSystemInterface;

// Stay possible throughout the gesture. AppKit keeps delivering direct
// contacts without taking clicks or trackpad gestures away from the view.
@interface QEngineTouchRecognizer : NSGestureRecognizer
- (instancetype)initWithWindow:(QWindow *)window;
@end

@implementation QEngineTouchRecognizer {
    QPointer<QWindow> window_;
    QPointingDevice *device_;
    NSMutableDictionary *ids_;
    int next_;
    QMap<int, Input::TouchPoint> points_;
}

- (instancetype)initWithWindow:(QWindow *)window {
    if ((self = [super initWithTarget:nil action:nil])) {
        window_ = window;
        ids_ = [NSMutableDictionary dictionary];
        self.allowedTouchTypes = NSTouchTypeMaskDirect;
        self.delaysPrimaryMouseButtonEvents = NO;
        self.delaysSecondaryMouseButtonEvents = NO;
        self.delaysOtherMouseButtonEvents = NO;
        self.delaysKeyEvents = NO;
        self.delaysMagnificationEvents = NO;
        self.delaysRotationEvents = NO;
        device_ = new QPointingDevice("QEngine direct touch", 0x51454d54,
                                      QInputDevice::DeviceType::TouchScreen,
                                      QPointingDevice::PointerType::Finger,
                                      QInputDevice::Capability::Position, 10, 0, {}, {}, qApp);
        Input::registerInputDevice(device_);
    }
    return self;
}

- (void)report:(NSEvent *)event phase:(NSTouchPhase)phase state:(QEventPoint::State)state {
    if (!window_)
        return;
    NSView *view = self.view;
    const NSRect bounds = view.bounds;
    bool changed = false;
    for (NSTouch *touch in [event touchesMatchingPhase:phase inView:view]) {
        if (touch.type != NSTouchTypeDirect)
            continue;
        NSNumber *number = ids_[touch.identity];
        if (!number) {
            if (state != QEventPoint::Pressed)
                continue;
            ids_[touch.identity] = number = @(++next_);
        }
        auto &point = points_[number.intValue];
        point.id = number.intValue;
        point.state = state;
        const NSPoint p = [touch locationInView:view];
        QPointF local(p.x - NSMinX(bounds),
                      view.isFlipped ? p.y - NSMinY(bounds) : NSMaxY(bounds) - p.y);
        point.area = QRectF(0, 0, 1, 1);
        point.area.moveCenter(QHighDpi::toNativePixels(window_->mapToGlobal(local), window_.data()));
        point.pressure = state == QEventPoint::Released ? 0 : 1;
        if (state == QEventPoint::Released)
            [ids_ removeObjectForKey:touch.identity];
        changed = true;
    }
    if (!changed)
        return;
    // Qt expects a complete frame, including stationary contacts.
    Input::handleTouchEvent(window_.data(), device_, points_.values());
    for (auto it = points_.begin(); it != points_.end();) {
        if (it->state == QEventPoint::Released)
            it = points_.erase(it);
        else {
            it->state = QEventPoint::Stationary;
            ++it;
        }
    }
}

- (void)touchesBeganWithEvent:(NSEvent *)event {
    [self report:event phase:NSTouchPhaseBegan state:QEventPoint::Pressed];
}
- (void)touchesMovedWithEvent:(NSEvent *)event {
    [self report:event phase:NSTouchPhaseMoved state:QEventPoint::Updated];
}
- (void)touchesEndedWithEvent:(NSEvent *)event {
    [self report:event phase:NSTouchPhaseEnded state:QEventPoint::Released];
}
- (void)touchesCancelledWithEvent:(NSEvent *)event {
    if (window_ && !points_.isEmpty())
        Input::handleTouchCancelEvent(window_.data(), device_);
    points_.clear();
    [ids_ removeAllObjects];
}
@end

void installDirectTouch(QWindow *window) {
    if (@available(macOS 27.0, *)) {
        NSView *view = (__bridge NSView *)reinterpret_cast<void *>(window->winId());
        [view addGestureRecognizer:[[QEngineTouchRecognizer alloc] initWithWindow:window]];
    }
}
