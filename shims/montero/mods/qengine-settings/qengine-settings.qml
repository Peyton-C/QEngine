// QEngine's entry in Engine's Settings: which QEngine build this is, at the end
// of the About page, below Engine's own version, which it leaves as it is.
//
// Nothing of Engine's QML is replaced or copied. Engine tells which Settings
// page is showing through PlanckGUI.views.controlCenter.currentFlickable, a
// Flickable whose content is a ColumnLayout of entries; when that page holds
// Engine's "ProductName" entry it is About, and QEngine's own entry
// (QEngineEntry.qml) is created as one more child of that layout. Engine
// destroys the page's items when it rebuilds the page, the entry with them,
// so it is added again whenever About is shown without one. Fitted to Engine
// 5.3.0, where that is how Settings is built; build_profile.sh keeps the mod
// out of other releases.
//
// The fields shown come from qengine-display.js, which build_info.py writes
// for each build: version, revision, profile, build date and build ID only.
import QtQuick
import Montero 1.0
import "qrc:/qengine/settings"

Item {
	id: hook

	property var controlCenter: null
	readonly property var page: controlCenter ? controlCenter.currentFlickable : null

	onPageChanged: insert()

	function findControlCenter() {
		try {
			if (typeof PlanckGUI !== "undefined" && PlanckGUI.views && PlanckGUI.views.controlCenter)
				controlCenter = PlanckGUI.views.controlCenter
		} catch (e) {
		}
	}

	function child(parentItem, name) {
		const kids = parentItem ? parentItem.children : []
		for (let i = 0; i < kids.length; i++)
			if (kids[i].objectName === name)
				return kids[i]
		return null
	}

	function insert() {
		const p = page
		if (!p || !p.contentItem)
			return
		const layout = p.contentItem.children.length > 0 ? p.contentItem.children[0] : null
		const product = child(layout, "ProductName")
		if (!product || child(layout, "QEngine_Entry"))
			return
		// An entry of Engine's to take sizes, colours and fonts from.
		let reference = null
		for (let i = 0; i < layout.children.length && !reference; i++)
			if (layout.children[i].objectName.indexOf("Entry") >= 0)
				reference = layout.children[i]
		const entry = entryComponent.createObject(layout, { reference: reference, headline: product })
		Montero.log("qengine-settings: " + (entry ? "added the QEngine entry to About" : "could not create the QEngine entry"))
	}

	// currentFlickable notifies when it changes on 5.3.0; this covers a
	// release where it would not, and the control centre appearing late.
	Timer {
		interval: 1000
		running: true
		repeat: true
		onTriggered: {
			if (!hook.controlCenter)
				hook.findControlCenter()
			hook.insert()
		}
	}

	Component {
		id: entryComponent
		QEngineEntry {}
	}

	Component.onCompleted: findControlCenter()
}
