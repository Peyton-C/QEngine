import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import QtQuick.Dialogs

Item {
    id: manager
    required property var preferences
    property var target: ({})
    signal powerRequested(string name, bool running)

    function context(row, x, y) {
        target = row;
        menu.popup(x, y);
    }
    function settings() {
        settingsDialog.open();
    }
    function edit(row) {
        if (confirmRemove.visible || progress.visible || editor.visible || settingsDialog.visible)
            return;
        target = row || {};
        product.currentIndex = row ? device.products.findIndex(p => p.product === row.product) : 0;
        firmware.text = target.firmwarePath || "";
        name.text = target.instance || "";
        advanced.checked = false;
        montero.checked = !!target.montero;
        audioCard.text = target.audioCard || "";
        size.text = "";
        editor.open();
    }
    function submit(options, existing) {
        device.build(options, existing);
        progress.open();
    }
    Menu {
        id: menu
        property bool idle: !device.busy && !manager.target.running
        MenuItem {
            text: manager.target.running ? "Stop" : "Start"
            enabled: !device.busy
            onTriggered: manager.powerRequested(manager.target.instance, manager.target.running)
        }
        MenuSeparator {}
        MenuItem {
            objectName: "editDevice"
            text: "Edit…"
            enabled: menu.idle
            onTriggered: manager.edit(manager.target)
        }
        MenuItem {
            objectName: "rebuildDevice"
            text: "Rebuild"
            enabled: menu.idle && !!manager.target.firmwarePath
            onTriggered: manager.submit(manager.target, true)
        }
        MenuItem {
            text: Qt.platform.os === "osx" ? "Show in Finder" : "Show in File Manager"
            onTriggered: device.reveal(manager.target.instance)
        }
        MenuItem {
            text: "Copy SSH Command"
            enabled: !!(manager.target.session?.ssh || manager.target.ssh)
            onTriggered: device.copySsh(manager.target.session?.ssh || manager.target.ssh)
        }
        MenuSeparator {}
        MenuItem {
            objectName: "removeDevice"
            text: "Remove…"
            enabled: menu.idle
            onTriggered: confirmRemove.open()
        }
    }
    component Sheet: Dialog {
        anchors.centerIn: parent
        modal: true
        width: Math.min(manager.width - 40, 520)
        padding: 20
        background: Rectangle {
            color: "#202229"
            border.color: "#40444d"
            radius: 12
        }
    }
    Sheet {
        id: confirmRemove
        height: 205
        title: "Remove device?"
        standardButtons: Dialog.Cancel | Dialog.Discard
        onOpened: {
            standardButton(Dialog.Discard).text = "Remove";
            standardButton(Dialog.Discard).objectName = "confirmRemoval";
        }
        onDiscarded: {
            close();
            device.remove(manager.target.instance);
        }
        Label {
            width: parent.width
            wrapMode: Text.Wrap
            text: "Permanently delete “" + (manager.target.instance || "") + "” and all disks and saved data in its folder? This cannot be undone."
        }
    }
    FileDialog {
        id: picker
        title: "Choose firmware"
        nameFilters: ["Firmware images (*.img *.IMG)", "All files (*)"]
        onAccepted: firmware.text = device.localPath(selectedFile)
    }
    Sheet {
        id: editor
        objectName: "editor"
        property bool editing: !!manager.target.instance
        title: editing ? "Edit device" : "New Device"
        height: Math.min(manager.height - 32, form.implicitHeight + 150)
        standardButtons: Dialog.Cancel | Dialog.Ok
        onOpened: {
            standardButton(Dialog.Ok).text = editing ? "Rebuild" : "Create";
            standardButton(Dialog.Ok).objectName = "submitBuild";
        }
        Binding {
            target: editor.standardButton(Dialog.Ok)
            property: "enabled"
            value: (editor.editing || name.acceptableInput) && !!firmware.text.trim() && product.currentIndex >= 0 && !device.busy
        }
        onAccepted: manager.submit({
            instance: name.text,
            product: product.currentValue,
            family: product.entry.family,
            firmwarePath: firmware.text.trim(),
            montero: product.entry.family === "engine" && montero.checked,
            audioCard: product.entry.family === "engine" && product.entry.architecture === "armhf" ? audioCard.text : "",
            size: size.text
        }, editing)
        ScrollView {
            anchors.fill: parent
            clip: true
            contentWidth: availableWidth
            ColumnLayout {
                id: form
                width: parent.width
                spacing: 8
                Label {
                    text: "Device"
                }
                ComboBox {
                    id: product
                    objectName: "product"
                    Layout.fillWidth: true
                    model: device.products
                    textRole: "model"
                    valueRole: "product"
                    readonly property var entry: model[currentIndex] || ({})
                    displayText: currentText + "   ·   " + (currentValue || "")
                }
                Label {
                    text: "Firmware image"
                }
                RowLayout {
                    TextField {
                        id: firmware
                        objectName: "firmware"
                        Layout.fillWidth: true
                        placeholderText: "Path to the update image"
                    }
                    Button {
                        text: "Browse…"
                        onClicked: picker.open()
                    }
                }
                Label {
                    text: "Instance name"
                }
                TextField {
                    id: name
                    objectName: "instanceName"
                    Layout.fillWidth: true
                    readOnly: editor.editing
                    placeholderText: "e.g. prime4-studio"
                    validator: RegularExpressionValidator {
                        regularExpression: /[a-zA-Z0-9_][a-zA-Z0-9_.-]*/
                    }
                }
                CheckBox {
                    id: advanced
                    objectName: "advanced"
                    text: "Advanced options"
                }
                ColumnLayout {
                    visible: advanced.checked
                    Layout.fillWidth: true
                    Label {
                        text: "Root filesystem size (bytes)"
                    }
                    TextField {
                        id: size
                        Layout.fillWidth: true
                        placeholderText: "Device default"
                    }
                    CheckBox {
                        id: montero
                        objectName: "montero"
                        visible: product.entry.family === "engine"
                        text: "Enable MONTERO"
                    }
                    TextField {
                        id: audioCard
                        visible: product.entry.architecture === "armhf" && product.entry.family === "engine"
                        Layout.fillWidth: true
                        placeholderText: "Audio card override (optional)"
                    }
                }
            }
        }
    }
    Sheet {
        id: progress
        objectName: "progress"
        title: device.buildName ? (device.cancelling ? "Cancelling…" : "Building " + device.buildName) : device.message === "build_cancelled" ? "Build cancelled" : device.message ? "Build failed" : "Build complete"
        width: Math.min(manager.width - 40, 720)
        height: Math.min(manager.height - 40, 480)
        closePolicy: device.busy ? Popup.NoAutoClose : Popup.CloseOnEscape
        ColumnLayout {
            anchors.fill: parent
            Label {
                Layout.fillWidth: true
                wrapMode: Text.WrapAnywhere
                maximumLineCount: 4
                elide: Text.ElideRight
                visible: !!text && text !== "build_cancelled"
                text: device.message
                color: "#ffce99"
            }
            ProgressBar {
                Layout.fillWidth: true
                indeterminate: device.busy
                visible: device.busy
            }
            ScrollView {
                Layout.fillWidth: true
                Layout.fillHeight: true
                TextArea {
                    readOnly: true
                    font.family: "monospace"
                    font.pixelSize: 12
                    text: device.buildLog
                    onTextChanged: cursorPosition = length
                }
            }
            Button {
                Layout.alignment: Qt.AlignRight
                enabled: !device.cancelling
                objectName: "buildAction"
                text: device.busy ? "Cancel build" : "Close"
                onClicked: device.busy ? device.cancelBuild() : progress.close()
            }
        }
    }
    component Accelerator: ComboBox {
        required property string arch
        required property string preference
        Layout.fillWidth: true
        objectName: preference
        readonly property var values: ["", ...(device.accelerators[arch] || [])]
        model: values.map(v => !v ? "Automatic" : v === "rootstock" ? "Rootstock" : v.toUpperCase())
        currentIndex: Math.max(0, values.indexOf(manager.preferences[preference]))
        onActivated: i => manager.preferences[preference] = values[i]
    }
    Sheet {
        id: settingsDialog
        title: "Settings"
        height: Math.min(implicitHeight, manager.height - 16)
        padding: manager.height < 680 ? 10 : 20
        standardButtons: Dialog.Close
        ScrollView {
            anchors.fill: parent
            clip: true
            contentWidth: availableWidth
            ScrollBar.vertical.policy: contentHeight > height ? ScrollBar.AlwaysOn : ScrollBar.AlwaysOff
            GridLayout {
                width: parent.width
                columns: 2
                columnSpacing: 20
                rowSpacing: manager.height < 680 ? 2 : 12
                Label {
                    text: "armv7 emulation"
                }
                Accelerator {
                    arch: "armhf"
                    preference: "acceleratorArmv7"
                }
                Label {
                    text: "arm64 emulation"
                }
                Accelerator {
                    arch: "arm64"
                    preference: "acceleratorArm64"
                }
                Label {
                    text: "Audio"
                }
                CheckBox {
                    text: "Host audio"
                    checked: manager.preferences.audio
                    onToggled: manager.preferences.audio = checked
                }
                Label {
                    text: "Graphics"
                }
                CheckBox {
                    text: "OpenGL acceleration"
                    checked: manager.preferences.gl
                    onToggled: manager.preferences.gl = checked
                }
                Label {
                    text: "Input"
                }
                CheckBox {
                    text: "Take control when connecting"
                    checked: manager.preferences.autoControl
                    onToggled: manager.preferences.autoControl = checked
                }
                Label {
                    text: "Mouse"
                }
                ColumnLayout {
                    spacing: 0
                    CheckBox {
                        objectName: "mouseSlides"
                        text: "Slide from Cue to Play and across pad zones"
                        checked: manager.preferences.mouseSlides
                        onToggled: manager.preferences.mouseSlides = checked
                    }
                    CheckBox {
                        objectName: "buttonLatch"
                        text: "Right-click to latch buttons and pads"
                        checked: manager.preferences.buttonLatch
                        onToggled: manager.preferences.buttonLatch = checked
                    }
                }
                Label {
                    text: "Device panel"
                }
                CheckBox {
                    objectName: "hideEmptyPanels"
                    text: "Hide side panels without controls"
                    checked: manager.preferences.hideEmptyPanels
                    onToggled: manager.preferences.hideEmptyPanels = checked
                }
                Label {
                    text: "Controls"
                }
                RowLayout {
                    Slider {
                        from: 0.2
                        to: 3
                        value: manager.preferences.sensitivity
                        onMoved: manager.preferences.sensitivity = value
                    }
                    Label {
                        text: "Jog " + manager.preferences.sensitivity.toFixed(1) + "×"
                    }
                }
                Label {
                    text: "Haptics"
                    visible: Qt.platform.os === "osx"
                }
                CheckBox {
                    visible: Qt.platform.os === "osx"
                    text: "Knob detents"
                    checked: manager.preferences.haptics
                    onToggled: manager.preferences.haptics = checked
                }
                Label {
                    Layout.columnSpan: 2
                    color: "#acb5c4"
                    Layout.fillWidth: true
                    wrapMode: Text.WordWrap
                    text: "Emulation, audio and graphics changes apply when you start or restart a guest VM."
                }
            }
        }
    }
}
