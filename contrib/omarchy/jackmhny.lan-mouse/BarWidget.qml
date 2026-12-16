import QtQuick
import qs.Commons
import qs.Commons as Commons
import qs.Ui as Ui
import "." as Local

Ui.BarWidget {
  id: root
  moduleName: "jackmhny.lan-mouse"
  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  readonly property string status: Local.Controller.status
  readonly property string failure: Local.Controller.failure
  readonly property bool warning: failure !== "" || ["failed", "retrying", "missing", "masked", "unavailable", "offline"].includes(status)
  readonly property string tooltip: {
    if (failure === "stop") return strings.t("stopFailed")
    if (failure === "start" && status !== "retrying") return strings.t("startFailed")
    return strings.t(status)
  }

  Component.onCompleted: Local.Controller.attach()
  Component.onDestruction: Local.Controller.detach()
  Translations { id: strings; directory: Qt.resolvedUrl("i18n") }

  Ui.BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    slotSize: Style.bar.statusSlot
    text: root.warning ? "󰀪" : "󰍽"
    active: root.warning
    dimmed: !active && (root.status === "off" || Local.Controller.busy)
    tooltipText: root.tooltip
    pressable: !Local.Controller.busy
    pressFeedbackButtons: Qt.LeftButton
    onPressed: mouseButton => {
      if (mouseButton === Qt.LeftButton) Local.Controller.toggle()
    }

    Rectangle {
      visible: root.status === "connected" && !root.warning
      width: Style.space(4)
      height: width
      radius: width / 2
      color: Commons.Color.accent
      x: Math.round(parent.width / 2 + Style.space(5))
      y: Math.round(parent.height / 2 + Style.space(2))
    }
  }
}
