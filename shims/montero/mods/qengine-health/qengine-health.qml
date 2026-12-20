// QEngine's health probe: a heartbeat from a QML timer inside Engine, and
// whether Engine's main objects are up, as versioned datagrams to QEngine's
// collector (shims/healthcollector) on the MONTERO channel
// "<MONTERO_SESSION>/qengine/health", or "qengine/health" without a session.
//
// Read-only: it reads the window and a few properties through Planck, the
// way the FLX10 feed does, and sets nothing. It sends no track names, paths or
// library contents, only counts and flags.
//
// One datagram a tick, a line of space-separated fields:
//   QEH 1 seq=N pid=P start=T gen=G root=0|1 window=0|1 visible=0|1 planck=0|1 decks=N
// QEH 1 is the format and its version. pid and start are this Engine process,
// which the collector checks against the sender's kernel credentials; gen is
// random per component, so a probe created again in one process starts a
// generation of its own. seq starts at 1 and goes up by one a tick, so the
// collector can tell a gap from a reordering.
import QtQuick
import Montero 1.0

Item {
	id: probe

	readonly property string channel: (Montero.session ? Montero.session + "/" : "") + "qengine/health"
	readonly property string generation: {
		let g = ""
		for (let i = 0; i < 4; i++)
			g += Math.floor(Math.random() * 0x10000).toString(16).padStart(4, "0")
		return g
	}
	property int seq: 0
	// Deck properties found so far, kept rather than asked for again a tick.
	property var decks: []

	function findDecks() {
		if (decks.length > 0)
			return
		try {
			if (typeof Planck === "undefined" || !Planck)
				return
			const found = []
			for (let d = 1; d <= 4; d++) {
				const p = Planck.getProperty("/Engine/Deck" + d + "/PlayState")
				if (p && p.translator)
					found.push(p)
			}
			decks = found
		} catch (e) {
		}
	}

	function planckUp() {
		try {
			return typeof Planck !== "undefined" && !!Planck
		} catch (e) {
			return false
		}
	}

	Component.onCompleted: Montero.log("qengine-health: probe up on " + channel)

	Timer {
		interval: 500
		running: true
		repeat: true
		triggeredOnStart: true
		onTriggered: {
			probe.findDecks()
			const win = probe.Window.window
			probe.seq++
			Montero.send(probe.channel, "QEH 1"
				+ " seq=" + probe.seq
				+ " pid=" + Montero.pid
				+ " start=" + Montero.startTicks
				+ " gen=" + probe.generation
				+ " root=" + (probe.parent ? 1 : 0)
				+ " window=" + (win ? 1 : 0)
				+ " visible=" + (win && win.visible ? 1 : 0)
				+ " planck=" + (probe.planckUp() ? 1 : 0)
				+ " decks=" + probe.decks.length)
		}
	}
}
