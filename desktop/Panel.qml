import QtQuick

Item {
    id: panel
    objectName: "devicePanel"
    property bool hideEmptyPanels: true
    property bool mouseSlides: true
    property bool buttonLatch: true
    property real sensitivity: 1
    function releaseLatches() {
        let released = false;
        for (let i = 0; i < controls.count; ++i) {
            const button = controls.itemAt(i);
            if (button?.latched) {
                button.unlatch();
                released = true;
            }
        }
        return released;
    }
    // The front strip sits below the top face. Crop it without recreating
    // the live controls or discarding lamp feedback when the setting changes.
    clip: hideEmptyPanels && !!device.panel.topSize
    implicitWidth: clip ? device.panel.topSize.width : device.panel.width
    implicitHeight: clip ? device.panel.topSize.height : device.panel.height
    readonly property real s: width / implicitWidth
    Canvas {
        id: face
        anchors.fill: parent
        Connections {
            target: device
            function onPanelChanged() {
                face.requestPaint();
            }
        }
        onWidthChanged: requestPaint()
        onHeightChanged: requestPaint()
        onPaint: {
            let c = getContext("2d");
            c.reset();
            c.scale(panel.s, panel.s);
            c.textAlign = "center";
            c.textBaseline = "middle";
            for (let e of device.panel.art) {
                let p = e.at, r = e.rect;
                c.lineWidth = .5;
                c.beginPath();
                if (e.kind === "panel" || e.kind === "frame") {
                    if (e.outline) {
                        for (let a of e.outline)
                            c.lineTo(a[0], a[1]);
                        c.closePath();
                    } else
                        c.roundedRect(r[0], r[1], r[2], r[3], e.radius || 1, e.radius || 1);
                    c.fillStyle = e.bg || e.color || "#17181b";
                    if (e.kind === "panel" || e.bg)
                        c.fill();
                    c.strokeStyle = e.edge || e.color || "#393a40";
                    c.stroke();
                    if (e.outline) {
                        c.lineWidth = 1.8;
                        c.strokeStyle = "rgba(0,0,0,.32)";
                        c.stroke();
                        c.lineWidth = .5;
                        c.strokeStyle = "rgba(255,255,255,.55)";
                        c.stroke();
                    }
                    if (e.pattern === "dots") {
                        c.save();
                        c.clip();
                        c.fillStyle = "rgba(0,0,0,.6)";
                        for (let j = 0; j < r[3]; j += 1.6)
                            for (let i = j % 3.2; i < r[2]; i += 2.4)
                                c.fillRect(r[0] + i, r[1] + j, 1, 1);
                        c.restore();
                    }
                    if (e.brushed) {
                        c.save();
                        c.clip();
                        for (let i = 0; i < r[3] * 3; i++) {
                            c.fillStyle = i % 2 ? "rgba(255,255,255,0.045)" : "rgba(0,0,0,0.09)";
                            c.fillRect(r[0], r[1] + i / 3, r[2], .08 + .09 * Math.sin(i * 13));
                        }
                        c.restore();
                    }
                } else if (e.kind === "text") {
                    const height = (e.size || device.panel.labelSize) * device.panel.textScale / .8;
                    c.save();
                    c.translate(p[0], p[1]);
                    // Paint at a fixed font size. Rounding small physical
                    // dimensions to whole pixels changes the legend spacing.
                    c.scale(height / 32, height / 32);
                    c.font = "bold 32px sans-serif";
                    c.fillStyle = e.color || "#dcdee0";
                    const lines = e.text.split("\n");
                    for (let i = 0; i < lines.length; i++)
                        c.fillText(lines[i], 0, (i - (lines.length - 1) / 2) * 34);
                    c.restore();
                } else if (e.kind === "hatch") {
                    c.fillStyle = e.color;
                    for (let i = 0; i < e.segments; i++)
                        c.fillRect(r[0] + i * r[2] / e.segments, r[1], r[2] / e.segments * (e.fill || .4), r[3]);
                } else if (e.kind === "icon") {
                    const h = e.size / 2;
                    const dir = e.icon === "triangle_down" ? 1 : -1;
                    c.moveTo(p[0] - h, p[1] - dir * h);
                    c.lineTo(p[0] + h, p[1] - dir * h);
                    c.lineTo(p[0], p[1] + dir * h);
                    c.fillStyle = e.color;
                    c.fill();
                } else if (e.from) {
                    c.moveTo(e.from[0], e.from[1]);
                    c.lineTo(e.to[0], e.to[1]);
                    c.strokeStyle = e.color || "#45464a";
                    c.stroke();
                } else if (p) {
                    c.arc(p[0], p[1], e.size / 2, 0, Math.PI * 2);
                    c.fillStyle = "#080809";
                    c.fill();
                    c.strokeStyle = "#62636a";
                    c.stroke();
                }
            }
        }
    }
    Repeater {
        id: controls
        model: device.panel.controls
        Control {
            scaleFactor: panel.s
            sensitivity: panel.sensitivity
            mouseSlides: panel.mouseSlides
            buttonLatch: panel.buttonLatch
        }
    }
}
