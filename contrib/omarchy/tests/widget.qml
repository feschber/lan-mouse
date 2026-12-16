import QtQuick
import Quickshell
import qs.Commons
import qs.Commons as Commons

ShellRoot {
  id: root
  property var first
  property var second
  property int step: 0
  readonly property var cases: [
    ["off", "", "off"], ["idle", "", "No peers"], ["off", "", "off"],
    ["off", "start", "could not start"], ["connected", "", "connected peer"],
    ["connected", "stop", "could not stop"], ["missing", "", "missing"],
    ["external", "", "outside"], ["retrying", "start", "stop automatic retries"],
    ["offline", "", "reconnect"], ["off", "", "off"]
  ]

  FloatingWindow {
    implicitWidth: 128
    implicitHeight: Style.bar.sizeHorizontal + 8
    color: Commons.Color.bar.background
    Rectangle { id: frame; anchors.fill: parent; color: Commons.Color.background }
  }

  function check(ok, message) {
    if (!ok) {
      console.error("WIDGET_FAIL step", step, message)
      Qt.quit()
      throw new Error(message)
    }
  }

  function mount() {
    const component = Qt.createComponent(Qt.resolvedUrl("plugin/BarWidget.qml"))
    check(component.status === Component.Ready, component.errorString())
    const widget = component.createObject(frame, {height: Style.bar.sizeHorizontal})
    check(widget && widget.implicitWidth > 0 && widget.implicitHeight > 0, "widget has no size")
    widget.anchors.centerIn = frame
    return widget
  }

  function advance() {
    const expected = cases[step]
    check(second.status === expected[0] && second.failure === expected[1], "unexpected state " + second.status + "/" + second.failure)
    check(second.tooltip.includes(expected[2]) && !second.tooltip.includes("<"), "bad tooltip " + second.tooltip)
    const button = second.children[0]
    check(button.active === [3, 5, 6, 8, 9].includes(step), "wrong failure color")
    check(button.dimmed === [0, 2, 10].includes(step), "wrong off opacity")
    if (step === 0 || step === 1) check(first.status === second.status, "screens disagree")
    if (step === cases.length - 1) {
      console.log("WIDGET_PASS")
      Qt.quit()
      return
    }
    if ([0, 1, 4, 6].includes(step)) {
      const file = Quickshell.env("HOME") + "/" + second.status + ".png"
      frame.grabToImage(result => {
        check(result.saveToFile(file), "render failed")
        click()
      })
    } else {
      click()
    }
  }

  function click() {
    if (step === 0) {
      first.children[0].triggerPress(Qt.RightButton)
      first.children[0].triggerPress(Qt.MiddleButton)
      check(second.children[0].pressable, "non-left click started an action")
    }
    if (step === 1) first.destroy()
    second.children[0].triggerPress(Qt.LeftButton)
    if (step === 0) {
      check(!first.children[0].pressable, "click lock missing on other screen")
      first.children[0].triggerPress(Qt.LeftButton)
    }
    step++
    settle.restart()
  }

  Timer {
    id: settle
    interval: 320
    onTriggered: root.advance()
  }

  Component.onCompleted: Qt.callLater(function() {
    first = mount()
    first.visible = false
    second = mount()
    settle.start()
  })
}
