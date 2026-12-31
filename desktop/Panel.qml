import QtQuick

Item {
    id: panel
    property real sensitivity: 1
    readonly property real s: width / device.panel.width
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
                    c.strokeStyle = e.edge || e.color;
                    c.stroke();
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
                    c.font = "bold " + Math.max(1.6, e.size * 1.6) + "px sans-serif";
                    c.fillStyle = e.color;
                    c.fillText(e.text, p[0], p[1]);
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
        model: device.panel.controls
        Control {
            scaleFactor: panel.s
            sensitivity: panel.sensitivity
        }
    }
}
