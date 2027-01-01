import QtQuick
import QtCore
import QtQuick.Controls
import QtQuick.Layouts
import QtQuick.Dialogs
import QEngine 1.0

ApplicationWindow {
    id: win
    visible: true
    width: 1440
    height: 900
    minimumWidth: 850
    minimumHeight: 480
    title: device.selected || device.preview ? "QEngine   /   " + (device.selected || device.preview) : "QEngine"
    color: "#101115"
    palette.base: "#14161c"
    palette.placeholderText: "#919bab"
    palette.window: "#202229"
    palette.text: "#eaeef4"
    palette.windowText: "#eaeef4"
    palette.button: "#292d35"
    palette.buttonText: "#eaeef4"
    palette.highlight: "#386ed1"
    property bool sidebar: true
    property bool screenOnly: false
    property bool inspect: false
    property bool full: visibility === Window.FullScreen
    property bool reveal: false
    property var row: device.instances.find(i => i.instance === device.selected) || {}
    property bool panelMode: !!device.panel.name && (!!device.preview || !screenOnly)
    property bool running: !!device.run.id
    Settings {
        id: prefs
        objectName: "preferences"
        property alias sidebar: win.sidebar
        property alias screenOnly: win.screenOnly
        property alias inspector: win.inspect
        property string acceleratorArm64: value("accelerator", "")
        property string acceleratorArmv7: value("accelerator", "")
        property bool autoControl: true
        property bool hideEmptyPanels: true
        property bool mouseSlides: true
        property bool buttonLatch: true
        property bool audio: true
        property bool gl: true
        property real sensitivity: 1
        property bool haptics: true
    }
    Binding {
        target: device
        property: "hostAudio"
        value: prefs.audio
    }
    Binding {
        target: device
        property: "useGl"
        value: prefs.gl
    }
    Binding {
        target: device
        property: "haptics"
        value: prefs.haptics
    }
    Binding {
        target: device
        property: "accelerator"
        value: {
            const arch = win.row.architecture;
            const choice = arch === "armhf" ? prefs.acceleratorArmv7 : prefs.acceleratorArm64;
            return device.accelerators[arch]?.includes(choice) ? choice : "";
        }
    }
    Binding {
        target: device
        property: "autoControl"
        value: prefs.autoControl
    }
    Manager {
        id: manager
        anchors.fill: parent
        preferences: prefs
        onPowerRequested: (name, running) => library.powerRequested(name, running)
    }
    Shortcut {
        sequences: [StandardKey.New]
        enabled: !device.busy
        onActivated: manager.edit(null)
    }
    Shortcut {
        sequences: [StandardKey.Preferences]
        onActivated: manager.settings()
    }
    onActiveChanged: if (!active)
        device.release()
    onPanelModeChanged: device.release()
    onClosing: device.control(false)
    Shortcut {
        sequence: "F11"
        onActivated: win.full ? win.showNormal() : win.showFullScreen()
    }
    Shortcut {
        sequence: "Escape"
        autoRepeat: false
        onActivated: if (!panel.releaseLatches() && win.full)
            win.showNormal()
    }
    Shortcut {
        sequence: "Ctrl+Shift+S"
        onActivated: win.screenOnly = !win.screenOnly
    }
    Shortcut {
        sequence: "Ctrl+I"
        onActivated: device.control(!device.writing)
    }
    Shortcut {
        sequence: "Ctrl+Tab"
        onActivated: {
            let rows = device.instances;
            if (rows.length)
                device.select(rows[(rows.findIndex(i => i.instance === device.selected) + 1) % rows.length].instance);
        }
    }
    FileDialog {
        id: image
        title: "Attach read-only USB image"
        onAccepted: device.media(selectedFile)
    }
    component Tool: Button {
        implicitHeight: 32
        font.pixelSize: header.width < 710 ? 12 : 13
        horizontalPadding: header.width < 710 ? 5 : 9
        background: Rectangle {
            color: parent.down ? "#3667ac" : parent.hovered ? "#383e48" : "#272b32"
            radius: 6
        }
    }
    FontLoader {
        id: icons
        source: "qrc:/icons/sidebar.ttf"
    }
    Sidebar {
        id: library
        anchors.left: parent.left
        anchors.top: parent.top
        anchors.bottom: parent.bottom
        visible: win.sidebar && !win.full
        width: visible ? Math.min(290, Math.max(215, win.width - 710)) : 0
        iconFont: icons.name
        onNewRequested: manager.edit(null)
        onSettingsRequested: manager.settings()
        onMenuRequested: (row, x, y) => manager.context(row, x, y)
        onPowerRequested: (name, wasRunning) => {
            if (device.selected !== name)
                device.select(name);
            if (device.selected === name && win.running === wasRunning)
                powerButton.clicked();
        }
    }
    Rectangle {
        id: header
        z: 3
        anchors.left: library.right
        anchors.right: parent.right
        height: visible ? 54 : 0
        color: "#1a1c22"
        visible: !win.full || win.reveal
        RowLayout {
            anchors.fill: parent
            anchors.margins: 10
            spacing: 6
            Tool {
                text: String.fromCodePoint(0xf06fd)
                font.family: icons.name
                font.pixelSize: 21
                Accessible.name: win.sidebar ? "Hide sidebar" : "Show sidebar"
                ToolTip.text: Accessible.name
                ToolTip.visible: hovered
                ToolTip.delay: 500
                visible: !win.full
                onClicked: win.sidebar = !win.sidebar
            }
            Tool {
                id: powerButton
                objectName: "power"
                text: device.busy ? "Working…" : win.running ? "Stop" : "Start"
                enabled: !!device.selected && !device.busy
                onClicked: win.running && !device.run.snapshot ? confirmStop.open() : device.power(false)
            }
            Tool {
                text: "Restart"
                enabled: win.running && device.run.snapshot
                onClicked: device.power(true)
            }
            Tool {
                text: win.panelMode ? "Screen" : "Panel"
                enabled: !!device.panel.name && !device.preview
                onClicked: win.screenOnly = !win.screenOnly
            }
            Tool {
                text: device.writing ? "Release input" : "Take control"
                enabled: device.connected
                onClicked: device.control(!device.writing)
            }
            Label {
                text: device.selected
                Layout.fillWidth: true
                horizontalAlignment: Text.AlignHCenter
                elide: Text.ElideMiddle
            }
            Tool {
                text: "USB"
                enabled: device.writing
                onClicked: usb.open()
                Menu {
                    id: usb
                    y: parent.height
                    MenuItem {
                        text: "Attach image read-only…"
                        onTriggered: image.open()
                    }
                    MenuItem {
                        text: "Eject"
                        onTriggered: device.media("")
                    }
                }
            }
            Tool {
                objectName: "openConsole"
                text: "Console"
                enabled: win.running
                onClicked: consoleView.open()
            }
            Tool {
                text: "Inspector"
                onClicked: win.inspect = !win.inspect
            }
            Tool {
                text: win.full ? "Exit" : "Fullscreen"
                onClicked: win.full ? win.showNormal() : win.showFullScreen()
            }
        }
    }
    Item {
        z: 4
        width: parent.width
        height: win.reveal ? 60 : 5
        HoverHandler {
            onHoveredChanged: win.reveal = hovered
        }
    }
    RowLayout {
        anchors {
            top: header.bottom
            left: library.right
            right: parent.right
            bottom: parent.bottom
        }
        spacing: 0
        Item {
            id: stage
            Layout.fillHeight: true
            Layout.fillWidth: true
            Panel {
                id: panel
                anchors.centerIn: parent
                visible: win.panelMode
                width: Math.min(parent.width - 20, (parent.height - 20) * implicitWidth / implicitHeight)
                height: width * implicitHeight / implicitWidth
                hideEmptyPanels: prefs.hideEmptyPanels
                mouseSlides: prefs.mouseSlides
                buttonLatch: prefs.buttonLatch
                sensitivity: prefs.sensitivity
            }
            readonly property real aspect: lcd.guestHeight ? lcd.guestWidth / lcd.guestHeight : 1.6
            readonly property real sw: Math.min(width - 24, (height - 24) * aspect)
            Rectangle {
                visible: !win.panelMode
                anchors.centerIn: parent
                width: lcd.width + 18
                height: lcd.height + 18
                color: device.panel.bezel.edge
                ColumnLayout {
                    anchors.fill: parent
                    anchors.margins: 1
                    spacing: 0
                    Repeater {
                        model: device.panel.bezel.bands
                        Rectangle {
                            required property var modelData
                            Layout.fillWidth: true
                            Layout.fillHeight: true
                            Layout.preferredHeight: modelData[1]
                            color: modelData[0]
                        }
                    }
                }
            }
            GuestScreenItem {
                id: lcd
                objectName: "lcd"
                controller: device
                x: win.panelMode ? panel.x + device.panel.lcd[0] * panel.s : (stage.width - width) / 2
                y: win.panelMode ? panel.y + device.panel.lcd[1] * panel.s : (stage.height - height) / 2
                width: win.panelMode ? device.panel.lcd[2] * panel.s : stage.sw
                height: win.panelMode ? device.panel.lcd[3] * panel.s : width / stage.aspect
                enabled: device.writing
                Rectangle {
                    anchors.fill: parent
                    color: "#07080a"
                    visible: !device.connected
                    Label {
                        anchors.centerIn: parent
                        text: win.running ? "Waiting for display" : device.preview || win.row.model || "Your library is empty"
                        width: parent.width
                        horizontalAlignment: Text.AlignHCenter
                        elide: Text.ElideRight
                        color: "#8994a2"
                    }
                }
            }
            Tool {
                anchors.horizontalCenter: parent.horizontalCenter
                y: parent.height / 2 + 24
                text: "New Device…"
                visible: !device.selected && !device.preview && !device.busy
                onClicked: manager.edit(null)
            }
            Tool {
                anchors.centerIn: parent
                visible: win.running && !device.connected && !!device.message
                text: "Reconnect"
                onClicked: device.select(device.selected)
            }
            Label {
                anchors.bottom: parent.bottom
                anchors.horizontalCenter: parent.horizontalCenter
                text: device.message
                visible: !!text
                color: "#ffce99"
                padding: 6
                background: Rectangle {
                    color: "#21232a"
                }
            }
        }
        Rectangle {
            visible: win.inspect && (!win.full || win.reveal)
            Layout.preferredWidth: 246
            Layout.fillHeight: true
            color: "#191b20"
            Column {
                x: 14
                y: 20
                spacing: 12
                Label {
                    text: "Session"
                    font.bold: true
                }
                Label {
                    width: 218
                    wrapMode: Text.WrapAnywhere
                    text: device.run.id || "Preview"
                    color: "#b7bfcd"
                }
                Label {
                    text: win.running ? device.run.accelerator + "  /  " + device.run.display + "\nVNC  " + (device.run.legacy || device.run.vnc) + "    MIDI  " + (device.run.midi || "—") + "\nSSH  " + (device.run.ssh || "—") : ""
                }
                Tool {
                    text: "Settings…"
                    onClicked: manager.settings()
                }
                Label {
                    width: 218
                    clip: true
                    font.family: "monospace"
                    font.pixelSize: 11
                    text: device.diagnostics
                }
            }
        }
    }
    Dialog {
        id: confirmStop
        anchors.centerIn: parent
        title: "Stop writable guest?"
        Label {
            text: "Stopping QEMU immediately can lose unsaved data."
        }
        standardButtons: Dialog.Ok | Dialog.Cancel
        onAccepted: device.power(false)
    }
    Dialog {
        id: consoleView
        title: "Serial console"
        anchors.centerIn: parent
        width: win.width * .8
        height: win.height * .7
        standardButtons: Dialog.Close
        modal: true
        onOpened: input.forceActiveFocus()
        onClosed: {
            device.closeConsole();
            input.clear();
            consoleError.text = "";
        }
        Connections {
            target: device
            function onInstanceChanged() {
                consoleView.close();
            }
        }
        ColumnLayout {
            anchors.fill: parent
            ScrollView {
                Layout.fillWidth: true
                Layout.fillHeight: true
                TextArea {
                    id: output
                    font.family: "monospace"
                    textFormat: TextEdit.PlainText
                    readOnly: true
                }
            }
            Label {
                id: consoleError
                visible: !!text
                color: "#ffce99"
            }
            RowLayout {
                TextField {
                    id: input
                    objectName: "consoleInput"
                    Layout.fillWidth: true
                    font.family: "monospace"
                    enabled: device.writing
                    placeholderText: enabled ? "Send a line to the guest" : "Take control to type"
                    onAccepted: {
                        consoleError.text = device.sendConsoleLine(text);
                        if (!consoleError.text)
                            clear();
                        forceActiveFocus();
                    }
                }
                Button {
                    text: device.writing ? "Send" : "Take control"
                    onClicked: {
                        if (device.writing)
                            input.accepted();
                        else
                            device.control(true);
                    }
                }
            }
        }
        Timer {
            interval: 250
            triggeredOnStart: true
            running: consoleView.visible
            repeat: true
            onTriggered: {
                const log = device.console();
                if (log !== output.text) {
                    output.text = log;
                    output.cursorPosition = output.length;
                }
            }
        }
    }
}
