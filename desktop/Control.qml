import QtQuick
import QEngine 1.0

Item {
    id: control
    required property var modelData
    required property real scaleFactor
    required property real sensitivity
    required property bool mouseSlides
    required property bool buttonLatch
    property alias contact: pointer
    readonly property var e: modelData
    readonly property var m: e.midi || ({})
    readonly property bool mappedMovement: typeof m.cc === "number" || (!encoder && m.cc?.length === 2)
    readonly property bool vinyl: jog && e.style === "vinyl"
    readonly property bool preview: !!device.preview || !device.run.id
    readonly property bool interactive: (preview || (device.writing && (!!e.midi || vinyl))) && !meter && e.kind !== "led"
    readonly property bool paddle: e.kind === "switch"
    readonly property bool rubber: e.kind === "pad"
    readonly property color cap: e.cap || e.lever || "#26282e"
    property var quarters: []
    property int hitQuarter: -1
    readonly property bool centered: e.detent ?? (e.kind === "knob" && !!e.bipolar)
    property real wheelValue: 0
    property real wheelTime: 0
    readonly property bool jog: e.kind === "jog"
    readonly property bool encoder: e.kind === "encoder"
    readonly property bool knob: e.kind === "knob" || encoder
    readonly property bool fader: e.kind === "fader"
    readonly property bool horizontal: e.orient === "h"
    readonly property bool meter: e.kind === "meter"
    readonly property real s: scaleFactor
    readonly property real diameter: typeof e.size === "number" ? e.size : 0
    readonly property real initialValue: paddle ? (e.value || 0) / ((e.positions || 2) - 1) : e.value ?? .5
    property real value: device.position(e.id || "", initialValue)
    property real turns: 0
    property real velocity: 0
    property real lastTime: 0
    property real lastAngle: 0
    property real pressY: 0
    property real startValue: 0
    property real steps: 0
    property bool momentary: false
    property bool latched: false
    readonly property bool held: momentary || latched
    onButtonLatchChanged: if (!buttonLatch)
        unlatch()
    property bool moved: false
    // A lamp that hasn't reported yet can show the skin's artwork. An
    // explicit off must extinguish that artwork, including the Play ring.
    property var lampOn: undefined
    property string rgb: ""
    readonly property bool lit: lampOn ?? (preview && !!e.lit)
    readonly property color light: rgb || e.lamp || e.halo || e.ring || e.color || "#81b5ff"
    readonly property color rim: lit ? light : lampOn === false ? "#24252a" : e.ring || e.halo || e.outline || (jog ? "#131316" : "#42434a")
    property int bars: 0
    property int peak: 0
    objectName: e.id || ""
    width: s * (meter ? e.rect[2] : fader ? horizontal ? e.length : 15 : diameter || e.size?.[0] || 10)
    height: s * (meter ? e.rect[3] : fader ? horizontal ? 15 : e.length : diameter || e.size?.[1] || 10)
    x: meter ? e.rect[0] * s : e.at[0] * s - width / 2
    y: meter ? e.rect[1] * s : e.at[1] * s - height / 2
    function stop() {
        momentary = false;
        wheelTime = 0;
        velocity = 0;
        coast.stop();
        steps = 0;
    }
    Connections {
        target: device
        function onInstanceChanged() {
            control.stop();
            control.turns = 0;
            control.value = device.position(e.id || "", initialValue);
        }
        function onReleaseInputsRequested(includeLocks) {
            pointer.cancelContacts();
            control.unlatch();
            if (e.lever && includeLocks)
                control.position(control.initialValue);
            control.stop();
        }
        function onChanged() {
            if (!device.writing) {
                control.lampOn = undefined;
                control.rgb = "";
                control.bars = 0;
                control.peak = 0;
                control.quarters = [];
            }
        }
        function onLevel(ch, address, v) {
            if (!meter || ch !== (m.ch ?? device.panel.channel) || address !== m.cc)
                return;
            if (m.peak_hold) {
                // JP24 and RMZ2 add 10 * (peak + 1) to the bar count
                // while holding a peak. JP24 at full scale sends 10 or 120.
                const full = e.segments === 10 && (v === 10 || v === 120);
                control.bars = full ? 10 : v % 10;
                control.peak = Math.max(0, Math.floor((v - control.bars) / 10) - 1);
            } else
                control.bars = m.levels ? Math.max(0, m.levels.filter(t => v >= t).length - 1) : Math.round(v * e.segments / 127);
        }
        function onLamp(ch, address, color, on) {
            if (ch !== (m.pad !== undefined ? 16 : m.lamp_ch ?? m.ch ?? device.panel.channel))
                return;
            if (m.lamp_type === "note" && color || m.lamp_type === "rgb" && !color)
                return;
            const n = m.pad ?? m.lamp ?? m.note;
            // Layout lists can be Qt sequences rather than JavaScript arrays.
            if (n?.length) {
                if (!color)
                    return;
                let i = n.indexOf(address);
                if (i >= 0) {
                    // MPCe numbers the bottom pair first. The panel draws
                    // from the top left, as it does for the Prime 4 G2.
                    if (m.pad !== undefined)
                        i ^= 2;
                    let parts = control.quarters.slice();
                    parts[i] = on ? color : control.cap;
                    control.quarters = parts;
                }
                return;
            }
            // Jog touch and some button echoes share the RGB address.
            if (n !== address || (!color && (jog || control.rgb)))
                return;
            control.rgb = color;
            control.lampOn = on;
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
    function switchPosition(p) {
        const intervals = (e.positions || m.values?.length || 2) - 1;
        const v = width > height ? p.x / width : 1 - p.y / height;
        return Math.round(Math.max(0, Math.min(1, v)) * intervals) / intervals;
    }
    function padPosition(p) {
        hitQuarter = (p.x >= width / 2 ? 1 : 0) + (p.y >= height / 2 ? 2 : 0);
        device.pad(e.id, hitQuarter, p.x / width, 1 - p.y / height);
    }
    function pressButton(p) {
        if (e.quadrants)
            padPosition(p);
        else if (m.note !== undefined)
            device.note(e.id, true);
    }
    function unlatch() {
        if (!latched)
            return;
        latched = false;
        if (m.note !== undefined)
            device.note(e.id, false);
    }
    function position(raw) {
        let v = Math.max(0, Math.min(1, raw));
        if (centered && Math.abs(v - .5) <= (fader ? .015 : .035))
            v = .5;
        if (v === value)
            return;
        const crossed = (value < .5 && v >= .5) || (value > .5 && v <= .5);
        if (v === 0 || v === 1 || (centered && crossed))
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
        enabled: control.interactive && !control.latched
        onBegan: (slot, p) => {
            control.stop();
            control.momentary = true;
            control.moved = false;
            control.startValue = control.value;
            control.pressY = p.y;
            control.lastTime = Date.now();
            control.lastAngle = Math.atan2(p.y - height / 2, p.x - width / 2);
            if (encoder && m.touch !== undefined)
                device.touchEncoder(e.id, true);
            if (!encoder && !paddle)
                control.pressButton(p);
            if (paddle) {
                const next = control.switchPosition(p);
                control.position(e.lock && next === 1 && control.value === 1 ? control.initialValue : next);
            }
            if (fader)
                control.position(horizontal ? p.x / width : 1 - p.y / height);
        }
        onMouseDragged: p => {
            if (!control.mouseSlides || !control.momentary)
                return;
            if (e.quadrants && contains(p))
                control.padPosition(p);
            else if (e.id === "cue" || e.id?.endsWith(".cue")) {
                const point = control.mapToItem(control.parent, p);
                const target = control.parent.childAt(point.x, point.y);
                if (target?.objectName === e.id.slice(0, -3) + "play")
                    pointer.slideTo(target.contact);
            }
        }
        onEnded: (slot, p, canceled) => {
            if (!control.momentary)
                return;
            control.momentary = false;
            if (!canceled && encoder && !control.moved)
                device.note(e.id, true);
            if (paddle && e.lever && (canceled || !e.lock || control.value !== 1))
                control.position(control.initialValue);
            else if (!paddle && m.note !== undefined)
                device.note(e.id, false);
            if (encoder && m.touch !== undefined)
                device.touchEncoder(e.id, false);
            if (canceled)
                control.stop();
            else if (jog && Date.now() - control.lastTime < 75 && Math.abs(control.velocity) > .1)
                coast.start();
        }
        onDragged: (slot, p) => {
            if (!control.momentary)
                return;
            if (jog) {
                let a = Math.atan2(p.y - height / 2, p.x - width / 2), d = a - control.lastAngle;
                let turn = Math.atan2(Math.sin(d), Math.cos(d)) * sensitivity / (2 * Math.PI);
                let now = Date.now();
                control.velocity = .6 * control.velocity + .4 * turn * 1000 / Math.max(5, now - control.lastTime);
                control.lastTime = now;
                control.lastAngle = a;
                control.rotate(turn);
            } else if (paddle && e.lever)
                control.position(control.switchPosition(p));
            else if (fader)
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
        enabled: (control.preview || (device.writing && control.mappedMovement)) && !control.held && (control.jog || control.knob || control.fader)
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
            else {
                // A mouse notch moves the same distance at every panel zoom.
                // Accumulate fine trackpad motion through the centre detent.
                const pixels = horizontal ? event.pixelDelta.x || event.pixelDelta.y : event.pixelDelta.y || event.pixelDelta.x;
                const angle = horizontal ? event.angleDelta.x || event.angleDelta.y : event.angleDelta.y || event.angleDelta.x;
                const now = Date.now();
                if (now - control.wheelTime > 350)
                    control.wheelValue = control.value;
                control.wheelTime = now;
                const delta = pixels ? pixels / 160 : angle / 4800;
                control.wheelValue = Math.max(0, Math.min(1, control.wheelValue + delta));
                if (control.centered && (control.value - .5) * (control.wheelValue - .5) < 0)
                    control.wheelValue = .5;
                control.position(control.wheelValue);
            }
        }
    }
    Loader {
        anchors.fill: parent
        sourceComponent: paddle ? toggle : jog ? platter : knob ? dial : fader ? slider : meter ? leds : button
    }
    Component {
        id: toggle
        Rectangle {
            radius: s
            color: "#08090c"
            border.color: "#393a3e"
            Rectangle {
                width: parent.width * (parent.width > parent.height ? .45 : .86)
                height: parent.height * (parent.width > parent.height ? .86 : .45)
                x: (parent.width - width) * (parent.width > parent.height ? value : .5)
                y: (parent.height - height) * (parent.width > parent.height ? .5 : 1 - value)
                radius: s
                color: control.cap
                border.color: Qt.lighter(control.cap, 1.6)
            }
        }
    }
    Component {
        id: button
        Rectangle {
            readonly property bool round: e.shape === "round" || e.kind === "led" || e.kind === "footswitch"
            readonly property bool glow: lit && (rubber || e.kind === "led" || e.lights === "cap") && !e.ring
            radius: round ? width / 2 : s * (e.radius || 1.2)
            color: "#0b0c10"
            border.color: rubber && control.preview && lampOn === undefined && !lit ? Qt.darker(light, 2.1) : control.rim
            border.width: Math.max(.8, s * (lit || rubber ? .85 : .42))
            MouseArea {
                anchors.fill: parent
                acceptedButtons: Qt.RightButton
                enabled: control.buttonLatch && control.interactive && !control.momentary && (control.preview || m.note !== undefined)
                onClicked: mouse => {
                    if (control.latched) {
                        control.unlatch();
                        return;
                    }
                    control.latched = true;
                    control.pressButton(Qt.point(mouse.x, mouse.y));
                }
            }
            Rectangle {
                visible: control.latched
                anchors.fill: parent
                anchors.margins: -Math.max(2, s * 1.25)
                radius: parent.radius + border.width
                color: "transparent"
                border.color: "#ffb248"
                border.width: Math.max(1.5, s * .85)
            }
            Rectangle {
                id: keyFace
                anchors.fill: parent
                anchors.margins: Math.max(.6, s * .8)
                radius: parent.radius
                scale: held ? .91 : 1
                readonly property color surface: parent.glow ? light : held ? "#474951" : control.cap
                gradient: Gradient {
                    GradientStop {
                        position: 0
                        color: Qt.lighter(keyFace.surface, 1.45)
                    }
                    GradientStop {
                        position: .17
                        color: keyFace.surface
                    }
                    GradientStop {
                        position: 1
                        color: Qt.darker(keyFace.surface, 1.32)
                    }
                }
                Rectangle {
                    visible: !!e.stripe
                    anchors.bottom: parent.bottom
                    width: parent.width
                    height: 1.5 * s
                    color: e.stripe || "transparent"
                }
                Repeater {
                    model: e.quadrants ? 4 : 0
                    Item {
                        required property int index
                        clip: true
                        width: parent.width / 2
                        height: parent.height / 2
                        x: index % 2 * width
                        y: Math.floor(index / 2) * height
                        Rectangle {
                            x: -parent.x
                            y: -parent.y
                            width: 2 * parent.width
                            height: 2 * parent.height
                            radius: 1.5 * s
                            readonly property color lampColor: control.quarters[parent.index] ?? (control.preview ? light : control.cap)
                            color: e.rim ? Qt.tint(control.cap, Qt.rgba(lampColor.r, lampColor.g, lampColor.b, .26)) : lampColor
                            border.color: lampColor
                            border.width: e.rim ? Math.max(1, 1.2 * s) : 0
                        }
                        Rectangle {
                            anchors.fill: parent
                            visible: held && control.hitQuarter === parent.index
                            color: "#66ffffff"
                        }
                    }
                }
                Repeater {
                    model: e.quadrants ? 2 : 0
                    Rectangle {
                        required property int index
                        anchors.centerIn: parent
                        width: index ? 1 : parent.width - 2 * s
                        height: index ? parent.height - 2 * s : 1
                        color: "#55000000"
                    }
                }
            }
            Text {
                text: e.label || (e.icon === "play_pause" ? "▶ Ⅱ" : e.icon === "note" ? "♪" : "")
                font.pixelSize: Math.max(3, s * (e.label_size || device.panel.labelSize) * device.panel.textScale / .8)
                font.bold: true
                horizontalAlignment: Text.AlignHCenter
                x: rubber ? 2 * s : (parent.width - width) / 2
                y: rubber ? s : e.label_at === "above" ? -height - s : e.label_at === "below" ? parent.height + s : (parent.height - height) / 2
                color: lit && !parent.glow ? light : lampOn === false && e.text ? "#85868c" : e.text || "#dadce2"
            }
            Text {
                text: e.sub || ""
                anchors.horizontalCenter: parent.horizontalCenter
                y: parent.height + s
                font.pixelSize: Math.max(3, 1.8 * s)
                color: e.sub_text || "#a3a5aa"
            }
        }
    }
    Component {
        id: dial
        Rectangle {
            radius: width / 2
            color: e.skirt || "#111216"
            border.color: control.rim
            border.width: Math.max(1, s * .5)
            Rectangle {
                anchors.centerIn: parent
                width: parent.width * .79
                height: width
                radius: width / 2
                gradient: Gradient {
                    GradientStop {
                        position: 0
                        color: Qt.lighter(control.cap, 1.8)
                    }
                    GradientStop {
                        position: .45
                        color: control.cap
                    }
                    GradientStop {
                        position: 1
                        color: Qt.darker(control.cap, 1.8)
                    }
                }
                Canvas {
                    anchors.fill: parent
                    visible: encoder || !!e.knurl || !!e.metal
                    onPaint: {
                        let c = getContext("2d");
                        c.reset();
                        c.translate(width / 2, height / 2);
                        if (e.metal && !encoder) {
                            for (let i = 0; i < 80; i++) {
                                c.fillStyle = "rgba(255,255,255," + (.36 * Math.pow(Math.cos(i * Math.PI / 40 + .55), 8)) + ")";
                                c.beginPath();
                                c.moveTo(0, 0);
                                c.arc(0, 0, width * .49, 0, Math.PI / 39);
                                c.fill();
                                c.rotate(Math.PI / 40);
                            }
                        }
                        if (encoder) {
                            const grooves = Math.max(12, Math.min(40, Math.round(width * .72)));
                            for (let i = 0; i < grooves; ++i) {
                                c.fillStyle = "rgba(0,0,0,.8)";
                                c.fillRect(-.8, width * .34, 1.2, width * .15);
                                c.fillStyle = "rgba(255,255,255,.26)";
                                c.fillRect(.4, width * .34, .7, width * .14);
                                c.rotate(2 * Math.PI / grooves);
                            }
                            return;
                        }
                        if (!e.knurl)
                            return;
                        c.fillStyle = "rgba(0,0,0,.5)";
                        for (let i = 0; i < 32; i++) {
                            c.fillRect(-.4, width * .41, .8, width * .09);
                            c.rotate(Math.PI / 16);
                        }
                    }
                }
                Rectangle {
                    visible: encoder
                    anchors.centerIn: parent
                    width: parent.width * .74
                    height: width
                    radius: width / 2
                    border.color: Qt.lighter(control.cap, 1.55)
                    gradient: Gradient {
                        GradientStop {
                            position: 0
                            color: Qt.darker(control.cap, 2.3)
                        }
                        GradientStop {
                            position: .6
                            color: control.cap
                        }
                        GradientStop {
                            position: 1
                            color: Qt.lighter(control.cap, 1.85)
                        }
                    }
                }
                Item {
                    anchors.fill: parent
                    rotation: encoder ? turns * 360 : value * 290 - 145
                    Rectangle {
                        anchors.horizontalCenter: parent.horizontalCenter
                        width: Math.max(1, s)
                        y: encoder ? parent.height * .15 : 0
                        height: parent.height * (encoder ? .21 : .42)
                        opacity: encoder ? .26 : 1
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
                width: s * (e.cap_size?.[0] || 14)
                height: s * (e.cap_size?.[1] || 10)
                x: (horizontal ? value : .5) * parent.width - width / 2
                y: (horizontal ? .5 : 1 - value) * parent.height - height / 2
                radius: s
                rotation: horizontal ? 90 : 0
                gradient: Gradient {
                    GradientStop {
                        position: 0
                        color: Qt.lighter(control.cap, 1.45)
                    }
                    GradientStop {
                        position: .45
                        color: Qt.darker(control.cap, 1.5)
                    }
                    GradientStop {
                        position: 1
                        color: control.cap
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
        Item {
            Canvas {
                anchors.fill: parent
                onPaint: {
                    let c = getContext("2d");
                    c.reset();
                    c.translate(width / 2, height / 2);
                    c.scale(width / 200, width / 200);
                    function disc(r, color) {
                        c.beginPath();
                        c.arc(0, 0, r, 0, Math.PI * 2);
                        c.fillStyle = color;
                        c.fill();
                    }
                    disc(100, "#08090c");
                    disc(98, vinyl ? "#55565a" : "#373a40");
                    for (let i = 0; !vinyl && i < 120; i++) {
                        c.rotate(Math.PI / 60);
                        c.fillStyle = "#121316";
                        c.fillRect(-1.1, 88, 2, 9);
                    }
                    disc(89, "#131316");
                    disc(87, "#0b0b0e");
                    for (let i = 0; i < 180; i++) {
                        let shine = Math.pow(Math.cos(i * Math.PI / 90 + .6), 6);
                        c.fillStyle = "rgba(210,215,225," + ((vinyl ? .09 : .22) * shine + .04) + ")";
                        c.beginPath();
                        c.moveTo(0, 0);
                        c.arc(0, 0, 86, 0, .036);
                        c.fill();
                        c.rotate(Math.PI / 90);
                    }
                    for (let r = 42; r < 86; r += 1.1) {
                        c.beginPath();
                        c.arc(0, 0, r, 0, 2 * Math.PI);
                        c.strokeStyle = vinyl && Math.round(r) % 13 === 0 ? "#020204" : "rgba(0,0,0,.38)";
                        c.lineWidth = .48;
                        c.stroke();
                    }
                    disc(100 * (e.display || .43), "#060608");
                    if (!vinyl && e.display) {
                        for (let i = 0; i < 60; i++) {
                            c.rotate(Math.PI / 30);
                            c.fillStyle = i % 5 ? "#3b444e" : "#8994a0";
                            c.fillRect(-.7, e.display * 80, 1.4, 4);
                        }
                    }
                }
            }
            Rectangle {
                anchors.centerIn: parent
                width: parent.width * .89
                height: width
                radius: width / 2
                color: "transparent"
                border.color: control.rim
                border.width: Math.max(1, parent.width * .01)
            }
            Item {
                anchors.fill: parent
                rotation: turns * 360
                Canvas {
                    visible: vinyl
                    anchors.fill: parent
                    onPaint: {
                        if (!visible)
                            return;
                        const c = getContext("2d");
                        c.reset();
                        c.translate(width / 2, height / 2);
                        c.scale(width / 200, width / 200);
                        for (let i = 0; i < 108; i++) {
                            c.rotate(Math.PI / 54);
                            for (let j = 0; j < 4; j++) {
                                c.fillStyle = "#f4f3f2";
                                c.beginPath();
                                c.arc(j % 2 ? 1.3 : -1.3, 90 + j * 2.4, .85, 0, Math.PI * 2);
                                c.fill();
                            }
                        }
                    }
                }
                Rectangle {
                    x: vinyl ? parent.width * .58 : (parent.width - width) / 2
                    y: vinyl ? (parent.height - height) / 2 : parent.height * .08
                    width: vinyl ? parent.width * .35 : 2 * s
                    height: vinyl ? 2 * s : 12 * s
                    color: "#f5f6fb"
                }
                Rectangle {
                    visible: vinyl
                    anchors.centerIn: parent
                    width: parent.width * .19
                    height: width
                    radius: width / 2
                    color: "#353538"
                    Rectangle {
                        anchors.centerIn: parent
                        width: 6 * s
                        height: width
                        radius: width / 2
                        color: "#c0c2c6"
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
                    color: e.colors?.[e.segments - index - 1] || "#71d75a"
                    readonly property int segment: e.segments - index
                    readonly property bool active: control.preview ? segment <= (e.value || 0) * e.segments : segment <= control.bars || segment === control.peak
                    opacity: active ? 1 : .12
                    border.width: 1
                    border.color: "#111215"
                }
            }
        }
    }
}
