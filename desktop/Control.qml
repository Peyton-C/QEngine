import QtQuick
import QEngine 1.0

Item {
    id: control
    required property var modelData
    required property real scaleFactor
    required property real sensitivity
    readonly property var e: modelData
    readonly property var m: e.midi
    readonly property bool jog: e.kind === "jog"
    readonly property bool encoder: e.kind === "encoder"
    readonly property bool knob: e.kind === "knob" || encoder
    readonly property bool fader: e.kind === "fader"
    readonly property bool horizontal: e.orient === "h"
    readonly property bool meter: e.kind === "meter"
    readonly property real s: scaleFactor
    readonly property real diameter: typeof e.size === "number" ? e.size : 0
    property real value: e.value ?? .5
    property real turns: 0
    property real velocity: 0
    property real lastTime: 0
    property real lastAngle: 0
    property real pressY: 0
    property real startValue: 0
    property real steps: 0
    property bool held: false
    property bool moved: false
    property bool lit: !device.writing && !!e.lit
    property color light: e.lamp || e.halo || e.ring || e.color || "#81b5ff"
    property int bars: 0
    objectName: e.id
    width: s * (meter ? e.rect[2] : fader ? horizontal ? e.length : 15 : diameter || e.size[0])
    height: s * (meter ? e.rect[3] : fader ? horizontal ? 15 : e.length : diameter || e.size[1])
    x: meter ? e.rect[0] * s : e.at[0] * s - width / 2
    y: meter ? e.rect[1] * s : e.at[1] * s - height / 2
    function stop() {
        held = false;
        velocity = 0;
        coast.stop();
        steps = 0;
    }
    Connections {
        target: device
        function onInstanceChanged() {
            control.stop();
            control.turns = 0;
            control.value = e.value ?? .5;
            control.light = e.lamp || e.halo || e.ring || e.color || "#81b5ff";
        }
        function onReleaseInputsRequested() {
            pointer.cancelContacts();
            control.stop();
        }
        function onChanged() {
            if (!device.writing) {
                control.lit = !!e.lit;
                control.bars = 0;
            }
        }
        function onLevel(ch, address, v) {
            if (meter && ch === (m.ch ?? device.panel.channel) && address === m.cc)
                control.bars = Math.round(v * e.segments / 127);
        }
        function onLamp(ch, address, color, on) {
            if (ch !== (m.lamp_ch ?? m.ch ?? device.panel.channel))
                return;
            let n = m.lamp ?? m.note;
            if (Array.isArray(n) ? !n.includes(address) : n !== address)
                return;
            control.lit = on;
            if (on && color)
                control.light = color;
        }
    }
    function rotate(delta) {
        turns += delta;
        if (jog)
            device.move(e.id, turns);
        else {
            steps += delta * 24;
            let ticks = Math.trunc(steps);
            if (ticks) {
                device.move(e.id, ticks);
                device.pulse();
                steps -= ticks;
                moved = true;
            }
        }
    }
    function position(raw) {
        let v = Math.max(0, Math.min(1, raw));
        if ((e.detent || e.bipolar) && Math.abs(v - .5) < .015)
            v = .5;
        if (v === value)
            return;
        if (v === 0 || v === 1 || v === .5)
            device.pulse();
        value = v;
        device.move(e.id, v);
    }
    Timer {
        id: coast
        interval: 16
        repeat: true
        onTriggered: {
            control.rotate(control.velocity * .016);
            control.velocity *= .92;
            if (Math.abs(control.velocity) < .01)
                stop();
        }
    }
    ContactItem {
        id: pointer
        anchors.fill: parent
        enabled: device.writing && !control.meter && e.kind !== "led"
        onBegan: (slot, p) => {
            control.stop();
            control.held = true;
            control.moved = false;
            control.startValue = control.value;
            control.pressY = p.y;
            control.lastTime = Date.now();
            control.lastAngle = Math.atan2(p.y - height / 2, p.x - width / 2);
            if (!encoder)
                device.note(e.id, true);
            if (fader)
                control.position(horizontal ? p.x / width : 1 - p.y / height);
        }
        onEnded: (slot, p, canceled) => {
            if (!control.held)
                return;
            control.held = false;
            if (!canceled && encoder && !control.moved)
                device.note(e.id, true);
            device.note(e.id, false);
            if (canceled)
                control.stop();
            else if (jog && Date.now() - control.lastTime < 75 && Math.abs(control.velocity) > .1)
                coast.start();
        }
        onDragged: (slot, p) => {
            if (!control.held)
                return;
            if (jog) {
                let a = Math.atan2(p.y - height / 2, p.x - width / 2), d = a - control.lastAngle;
                let turn = Math.atan2(Math.sin(d), Math.cos(d)) * sensitivity / (2 * Math.PI);
                let now = Date.now();
                control.velocity = .6 * control.velocity + .4 * turn * 1000 / Math.max(5, now - control.lastTime);
                control.lastTime = now;
                control.lastAngle = a;
                control.rotate(turn);
            } else if (fader)
                control.position(horizontal ? p.x / width : 1 - p.y / height);
            else if (knob) {
                let d = (control.pressY - p.y) / (s * 80);
                if (encoder) {
                    control.rotate(d - control.startValue + control.value);
                    control.startValue = control.value + d;
                } else
                    control.position(control.startValue + d);
            }
        }
    }
    WheelHandler {
        enabled: device.writing && !control.held && (control.jog || control.knob || control.fader)
        acceptedDevices: PointerDevice.Mouse | PointerDevice.TouchPad
        target: null
        onWheel: event => {
            coast.stop();
            let dx = event.pixelDelta.x || event.angleDelta.x / 8;
            let dy = event.pixelDelta.y || event.angleDelta.y / 8;
            if (jog) {
                let x = event.x - width / 2, y = event.y - height / 2;
                control.rotate((x * dy - y * dx) * sensitivity / (Math.max(400, x * x + y * y) * Math.PI * 2));
            } else if (encoder)
                control.rotate((dy || dx) / 360);
            else
                control.position(control.value + (horizontal ? (dx || dy) : (dy || dx)) / (fader ? (horizontal ? width : height) : 160));
        }
    }
    Loader {
        anchors.fill: parent
        sourceComponent: jog ? platter : knob ? dial : fader ? slider : meter ? leds : button
    }
    Component {
        id: button
        Rectangle {
            radius: e.shape === "round" || e.kind === "led" ? width / 2 : s * 1.2
            color: lit && (e.kind === "pad" || e.kind === "led" || e.lights === "cap") ? light : held ? "#474951" : e.cap || e.lever || "#22242a"
            border.color: lit ? light : e.outline || "#404148"
            border.width: Math.max(1, s * (lit ? 1 : .45))
            scale: held ? .94 : 1
            Text {
                anchors.centerIn: parent
                text: e.label || (e.icon === "play_pause" ? "▶ Ⅱ" : e.icon === "note" ? "♪" : "")
                font.pixelSize: Math.max(4, s * (e.label_size || 2) * 1.4)
                font.bold: true
                color: lit ? light : e.text || "#dadce2"
            }
        }
    }
    Component {
        id: dial
        Rectangle {
            radius: width / 2
            color: e.skirt || "#111216"
            border.color: lit ? light : "#48494e"
            border.width: Math.max(1, s * .5)
            Rectangle {
                anchors.centerIn: parent
                width: parent.width * .79
                height: width
                radius: width / 2
                gradient: Gradient {
                    GradientStop {
                        position: 0
                        color: e.metal ? "#ffffff" : Qt.lighter(e.cap, 1.5)
                    }
                    GradientStop {
                        position: .45
                        color: e.cap
                    }
                    GradientStop {
                        position: 1
                        color: e.metal ? "#888b93" : "#16171a"
                    }
                }
                Canvas {
                    anchors.fill: parent
                    visible: !!e.knurl
                    onPaint: {
                        let c = getContext("2d");
                        c.reset();
                        c.translate(width / 2, height / 2);
                        c.fillStyle = "rgba(0,0,0,.5)";
                        for (let i = 0; i < 32; i++) {
                            c.fillRect(-.4, width * .41, .8, width * .09);
                            c.rotate(Math.PI / 16);
                        }
                    }
                }
                Item {
                    anchors.fill: parent
                    rotation: encoder ? turns * 360 : value * 290 - 145
                    Rectangle {
                        anchors.horizontalCenter: parent.horizontalCenter
                        width: Math.max(1, s)
                        height: parent.height * .42
                        color: e.pointer || "#e5e7ed"
                    }
                }
            }
        }
    }
    Component {
        id: slider
        Item {
            Rectangle {
                anchors.centerIn: parent
                width: horizontal ? parent.width : 3 * s
                height: horizontal ? 3 * s : parent.height
                color: "#050507"
                border.color: "#34353a"
            }
            Repeater {
                model: e.ticks || 0
                Rectangle {
                    required property int index
                    x: horizontal ? index * control.width / (e.ticks - 1) : s
                    y: horizontal ? s : index * control.height / (e.ticks - 1)
                    width: horizontal ? 1 : s * 3
                    height: horizontal ? s * 3 : 1
                    color: "#949598"
                }
            }
            Rectangle {
                width: s * (horizontal ? 10 : 14)
                height: s * (horizontal ? 14 : 10)
                x: (horizontal ? value : .5) * parent.width - width / 2
                y: (horizontal ? .5 : 1 - value) * parent.height - height / 2
                radius: s
                rotation: horizontal ? 90 : 0
                gradient: Gradient {
                    GradientStop {
                        position: 0
                        color: "#eef0f4"
                    }
                    GradientStop {
                        position: .45
                        color: "#87888e"
                    }
                    GradientStop {
                        position: 1
                        color: "#c3c4c8"
                    }
                }
                Rectangle {
                    anchors.centerIn: parent
                    width: parent.width
                    height: s
                    color: "#17181a"
                }
            }
        }
    }
    Component {
        id: platter
        Rectangle {
            radius: width / 2
            color: "#07080a"
            border.color: lit ? light : "#393c45"
            border.width: s * 2
            Rectangle {
                anchors.centerIn: parent
                width: parent.width * .94
                height: width
                radius: width / 2
                gradient: Gradient {
                    GradientStop {
                        position: 0
                        color: "#495059"
                    }
                    GradientStop {
                        position: .33
                        color: "#202126"
                    }
                    GradientStop {
                        position: .86
                        color: "#101115"
                    }
                    GradientStop {
                        position: 1
                        color: "#35373b"
                    }
                }
                Rectangle {
                    anchors.centerIn: parent
                    width: parent.width * .93
                    height: width
                    radius: width / 2
                    color: "#17181b"
                    border.color: "#52545a"
                }
                Rectangle {
                    anchors.centerIn: parent
                    width: parent.width * e.display
                    height: width
                    radius: width / 2
                    color: "#07080b"
                    border.color: held ? light : "#373942"
                }
                Item {
                    anchors.fill: parent
                    rotation: turns * 360
                    Canvas {
                        anchors.fill: parent
                        onPaint: {
                            let c = getContext("2d");
                            c.reset();
                            c.translate(width / 2, height / 2);
                            for (let i = 0; i < 96; i++) {
                                c.fillStyle = i % 4 === 0 ? "#686972" : "#34363a";
                                c.fillRect(-.6, width * .469, 1.2, width * .024);
                                c.rotate(Math.PI / 48);
                            }
                        }
                    }
                    Rectangle {
                        anchors.horizontalCenter: parent.horizontalCenter
                        y: parent.height * .07
                        width: 2 * s
                        height: 12 * s
                        color: "#f9fbff"
                    }
                }
            }
        }
    }
    Component {
        id: leds
        Column {
            Repeater {
                model: e.segments
                Rectangle {
                    required property int index
                    width: control.width
                    height: control.height / e.segments
                    color: e.colors[e.segments - index - 1]
                    opacity: index >= e.segments - bars ? 1 : .12
                    border.width: 1
                    border.color: "#111215"
                }
            }
        }
    }
}
