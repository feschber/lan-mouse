import QtQuick
import Quickshell.Io
import qs.Commons
import qs.Ui

BarWidget {
  id: root
  moduleName: "jackmhny.lan-mouse"
  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight
  property string status: ""
  property bool commandFailed: false
  readonly property bool runningService: status === "active" || status === "reloading" || status === "activating"

  Translations { id: strings; directory: Qt.resolvedUrl("i18n") }

  Process {
    id: monitor
    command: ["/usr/bin/python", Qt.resolvedUrl("watch.py").toString().replace(/^file:\/\//, "")]
    running: true
    stdout: SplitParser { onRead: line => root.status = line.trim() }
    onExited: retry.start()
  }
  Timer { id: retry; interval: 5000; onTriggered: monitor.running = true }

  Process {
    id: action
    onExited: code => root.commandFailed = code !== 0
  }

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    slotSize: Style.bar.statusSlot
    text: "󰍽"
    active: root.commandFailed || root.status === "failed"
    opacity: action.running ? 0.65 : root.runningService || active ? 1 : 0.45
    tooltipText: strings.t(action.running ? "busy" : active ? "failed" : root.runningService ? "on" : "off")
    onPressed: function(mouseButton) {
      if (mouseButton !== Qt.LeftButton || action.running || !root.status) return
      action.command = ["systemctl", "--user", root.runningService ? "stop" : "start", "lan-mouse.service"]
      action.running = true
    }
  }
}
