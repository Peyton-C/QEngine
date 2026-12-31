import QtQuick
import QtQuick.Controls

Rectangle {
    id: sidebar
    required property string iconFont
    signal newRequested
    signal settingsRequested
    signal menuRequested(var row, real x, real y)
    signal powerRequested(string name, bool running)
    color: "#1d1b22"

    // The same family colours and Material Design Icons as the ImGui sidebar.
    function badge(family, code) {
        switch (family) {
        case "engine":
            return ["#29bd6b", 0xf0ec2];
        case "mpc":
        case "mpc-sample":
            return ["#d61c26", 0xf0570];
        case "headrush":
            return ["#736694", code === "HV03" ? 0xf0370 : (code === "HG08" || code === "HG03") ? 0xf0456 : 0xf02c4];
        case "drummodule":
            return ["#5c7a99", 0xf0aa5];
        default:
            return ["#6b6b78", 0xf0625];
        }
    }

    Label {
        x: 16
        height: 54
        verticalAlignment: Text.AlignVCenter
        text: "QEngine"
        font.pixelSize: 22
        font.bold: true
    }
    Button {
        objectName: "newDevice"
        anchors.right: parent.right
        anchors.rightMargin: 12
        y: 11
        text: sidebar.width < 250 ? "+  New" : "+  New Device"
        Accessible.name: "New Device"
        height: 32
        enabled: !device.busy
        onClicked: sidebar.newRequested()
    }
    Column {
        id: footer
        anchors.bottom: parent.bottom
        anchors.margins: 10
        x: 10
        width: parent.width - 20
        spacing: 6
        ComboBox {
            width: parent.width
            model: device.layouts
            displayText: device.preview || "Preview layout…"
            currentIndex: device.layouts.indexOf(device.preview)
            enabled: !device.busy
            onActivated: index => device.showLayout(device.layouts[index])
        }
        Button {
            width: parent.width
            objectName: "openSettings"
            text: "Settings…"
            onClicked: sidebar.settingsRequested()
        }
    }
    ListView {
        anchors.fill: parent
        anchors.topMargin: 60
        anchors.bottomMargin: footer.height + 18
        anchors.leftMargin: 10
        anchors.rightMargin: 10
        clip: true
        spacing: 4
        model: device.instances
        delegate: Rectangle {
            id: row
            required property var modelData
            objectName: "row-" + modelData.instance
            readonly property bool selected: modelData.instance === device.selected
            readonly property var icon: sidebar.badge(modelData.family, modelData.product)
            width: ListView.view.width
            height: 56
            radius: 8
            color: selected ? "#303f55" : hover.hovered ? "#2a2830" : sidebar.color
            HoverHandler {
                id: hover
            }
            TapHandler {
                onTapped: if (!row.selected)
                    device.select(row.modelData.instance)
            }
            TapHandler {
                acceptedButtons: Qt.RightButton
                onTapped: point => {
                    const p = row.mapToItem(sidebar, point.position);
                    sidebar.menuRequested(row.modelData, p.x, p.y);
                }
            }
            Rectangle {
                x: 8
                y: 9
                width: 38
                height: 38
                radius: 9
                gradient: Gradient {
                    GradientStop {
                        position: 0
                        color: Qt.tint(row.icon[0], "#1cffffff")
                    }
                    GradientStop {
                        position: 0.5
                        color: Qt.tint(row.icon[0], "#1cffffff")
                    }
                    GradientStop {
                        position: 0.5
                        color: row.icon[0]
                    }
                    GradientStop {
                        position: 1
                        color: row.icon[0]
                    }
                }
                Text {
                    anchors.centerIn: parent
                    font.family: sidebar.iconFont
                    font.pixelSize: 24
                    color: "#f5ffffff"
                    text: String.fromCodePoint(row.icon[1])
                }
                Rectangle {
                    visible: row.modelData.running
                    x: 30
                    y: 30
                    width: 12
                    height: 12
                    radius: 6
                    border.width: 2
                    border.color: row.color
                    color: "#78dfaf"
                }
            }
            Column {
                x: 56
                width: row.width - x - (action.visible ? 40 : 8)
                anchors.verticalCenter: parent.verticalCenter
                spacing: 2
                Label {
                    width: parent.width
                    font.pixelSize: 15
                    font.weight: Font.DemiBold
                    elide: Text.ElideRight
                    text: row.modelData.instance
                }
                Label {
                    width: parent.width
                    font.pixelSize: 12
                    color: "#b7bfcd"
                    elide: Text.ElideRight
                    text: (sidebar.width < 270 ? row.modelData.product : row.modelData.model || row.modelData.product) + "  " + row.modelData.version
                }
            }
            Button {
                id: action
                anchors.right: parent.right
                anchors.rightMargin: 8
                anchors.verticalCenter: parent.verticalCenter
                width: 28
                height: 28
                padding: 0
                visible: row.selected || hover.hovered || row.modelData.running
                enabled: !device.busy
                Accessible.name: (row.modelData.running ? "Stop " : "Start ") + row.modelData.instance
                ToolTip.text: Accessible.name
                ToolTip.visible: hovered
                ToolTip.delay: 500
                background: Rectangle {
                    radius: 14
                    color: action.down ? "#adb7c6" : action.hovered ? "white" : "#dadbe1"
                }
                contentItem: Text {
                    horizontalAlignment: Text.AlignHCenter
                    verticalAlignment: Text.AlignVCenter
                    color: "#19191e"
                    font.family: sidebar.iconFont
                    font.pixelSize: 17
                    text: String.fromCodePoint(row.modelData.running ? 0xf04db : 0xf040a)
                }
                onClicked: sidebar.powerRequested(row.modelData.instance, row.modelData.running)
            }
        }
    }
}
