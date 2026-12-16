pragma Singleton

import QtQuick
import Quickshell.Io

// Omarchy mounts a bar per screen. Share the process and click lock, and
// release the process when the last copy of the widget leaves the bar.
QtObject {
  id: root

  property int users: 0
  property string status: "checking"
  property string failure: ""
  property bool pending: false
  readonly property bool busy: pending || status === "checking" || status === "starting" || status === "stopping"

  function attach() {
    if (++users === 1) start()
  }

  function detach() {
    if (--users === 0) {
      startup.stop()
      monitor.running = false
    }
  }

  function start() {
    status = "checking"
    failure = ""
    pending = false
    startup.restart()
    monitor.running = true
  }

  function unavailable() {
    startup.stop()
    status = "offline"
    failure = ""
    pending = false
  }

  function update(line) {
    // Only local catalog keys reach the shell tooltip. Never display a bus
    // error, a peer identifier or arbitrary output from the helper.
    const known = ["off", "starting", "retrying", "stopping", "running", "idle", "connected",
                   "failed", "missing", "masked", "unavailable", "external"]
    let data
    try {
      data = line.length <= 128 ? JSON.parse(line) : null
    } catch (_) {
      data = null
    }
    if (!data || !known.includes(data.state) || ![null, "start", "stop"].includes(data.error)) {
      monitor.running = false
      unavailable()
      return
    }
    startup.stop()
    status = data.state
    failure = data.error || ""
    pending = false
  }

  function toggle() {
    if (busy) return
    if (!monitor.running) {
      start()
      return
    }
    pending = true
    monitor.write("toggle\n")
  }

  property Process monitor: Process {
    command: ["lan-mouse-control", "watch"]
    stdinEnabled: true
    stdout: SplitParser { onRead: line => root.update(line) }
    onRunningChanged: if (!running && root.users > 0) root.unavailable()
  }

  // A failed exec may produce no exit signal. Retry only on a human click.
  property Timer startup: Timer {
    interval: 8000
    onTriggered: {
      root.monitor.running = false
      root.unavailable()
    }
  }
}
