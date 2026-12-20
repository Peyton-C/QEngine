// The QEngine entry on Engine's About page: a heading and five rows. Its sizes,
// colours and fonts are read from Engine's own items beside it, `reference`
// (an entry) and `headline` (the product name), so it follows Engine's style
// without importing or copying Engine's QML.
import QtQuick
import QtQuick.Layouts
import "qengine-display.js" as Display

Rectangle {
	id: entry
	objectName: "QEngine_Entry"

	property Item reference: null
	property Item headline: null

	function firstText(item) {
		if (!item)
			return null
		if (item.font !== undefined && item.text !== undefined && item.color !== undefined)
			return item
		for (let i = 0; i < item.children.length; i++) {
			const t = firstText(item.children[i])
			if (t)
				return t
		}
		return null
	}
	function firstRectangle(item) {
		if (!item)
			return null
		for (let i = 0; i < item.children.length; i++) {
			const c = item.children[i]
			if (c.color !== undefined && c.radius !== undefined)
				return c
		}
		return null
	}

	readonly property Item referenceText: firstText(reference)
	readonly property Item referenceSurface: firstRectangle(reference)
	readonly property color textColor: referenceText ? referenceText.color : "#ffffff"
	readonly property color dimColor: Qt.rgba(textColor.r, textColor.g, textColor.b, 0.6)

	Layout.fillWidth: true
	Layout.preferredWidth: reference ? reference.Layout.preferredWidth : 600
	Layout.preferredHeight: column.implicitHeight + 32
	Layout.topMargin: 16
	color: referenceSurface ? referenceSurface.color : "#1e1e1e"

	Column {
		id: column
		anchors {
			left: parent.left
			right: parent.right
			verticalCenter: parent.verticalCenter
			margins: 24
		}
		spacing: 8

		Text {
			text: "QEngine"
			color: entry.textColor
			font: entry.headline ? entry.headline.font : Qt.font({ pixelSize: 28 })
		}

		Repeater {
			model: [
				["Version", Display.version],
				["Revision", Display.revision],
				["Build profile", Display.profile],
				["Build date", Display.built],
				["Build ID", Display.buildId]
			]
			delegate: Item {
				required property var modelData
				width: column.width
				height: label.implicitHeight
				Text {
					id: label
					text: modelData[0]
					color: entry.dimColor
					font: entry.referenceText ? entry.referenceText.font : Qt.font({ pixelSize: 20 })
				}
				Text {
					anchors.right: parent.right
					text: modelData[1]
					color: entry.textColor
					font: label.font
				}
			}
		}
	}
}
