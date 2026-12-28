import QtQuick
import QtQuick.Shapes
import qs.Commons

// The Linux penguin that stands in for Basejump in the bar.
//
// It follows the Nerd Font `md-penguin` silhouette — a dome head, a wide
// rounded body, flippers angled down and out, and a cut-out beak — but is drawn
// rather than set as a glyph, so the flippers can move: held out while the
// microphone is open, tucked in against the body when it is not.
//
// Proportions come from the glyph's own outline, normalised into the 15-unit
// box it fits in, so the mark reads the same at bar size.
Item {
  id: root

  property color body: "white"
  // The bar's own background: the beak is cut out of the silhouette with it,
  // so the mark reads as one shape on any theme.
  property color cutout: "black"
  property bool wingsOut: false

  readonly property real u: Math.min(width / 15, height / 15)

  // The mark is drawn from overlapping shapes; without a layer, a dimmed
  // penguin blends each one separately and the overlaps glow lighter than the
  // rest. Compositing the group keeps the silhouette one flat tone.
  layer.enabled: opacity < 1

  implicitWidth: Style.space(15)
  implicitHeight: Style.space(15)

  // Flippers, behind the body. Out, they make the glyph's wide shoulders;
  // tucked, they slide in under it and fade, so the resting mark is a narrower
  // silhouette.
  Item {
    id: flippers
    anchors.fill: parent

    Rectangle {
      width: 2.2 * root.u
      height: 6.0 * root.u
      radius: width / 2
      color: root.body
      x: root.wingsOut ? 3.4 * root.u : 4.4 * root.u
      y: root.wingsOut ? 6.2 * root.u : 7.6 * root.u
      opacity: root.wingsOut ? 1 : 0
      transformOrigin: Item.Top
      rotation: root.wingsOut ? 40 : -8

      Behavior on opacity {
        NumberAnimation { duration: Style.duration(180); easing.type: Easing.OutCubic }
      }
      Behavior on rotation {
        NumberAnimation { duration: Style.duration(180); easing.type: Easing.OutCubic }
      }
      Behavior on x {
        NumberAnimation { duration: Style.duration(180); easing.type: Easing.OutCubic }
      }
      Behavior on y {
        NumberAnimation { duration: Style.duration(180); easing.type: Easing.OutCubic }
      }
    }

    Rectangle {
      width: 2.2 * root.u
      height: 6.0 * root.u
      radius: width / 2
      color: root.body
      x: root.wingsOut ? 9.4 * root.u : 8.0 * root.u
      y: root.wingsOut ? 6.2 * root.u : 7.6 * root.u
      opacity: root.wingsOut ? 1 : 0
      transformOrigin: Item.Top
      rotation: root.wingsOut ? -40 : 8

      Behavior on opacity {
        NumberAnimation { duration: Style.duration(180); easing.type: Easing.OutCubic }
      }
      Behavior on rotation {
        NumberAnimation { duration: Style.duration(180); easing.type: Easing.OutCubic }
      }
      Behavior on x {
        NumberAnimation { duration: Style.duration(180); easing.type: Easing.OutCubic }
      }
      Behavior on y {
        NumberAnimation { duration: Style.duration(180); easing.type: Easing.OutCubic }
      }
    }
  }

  // Body: widest low down, rounding off at the feet.
  Rectangle {
    anchors.horizontalCenter: parent.horizontalCenter
    y: 4.6 * root.u
    width: 10.4 * root.u
    height: 10.4 * root.u
    radius: width / 2
    color: root.body
  }

  // Head: the dome that rises out of the body.
  Rectangle {
    anchors.horizontalCenter: parent.horizontalCenter
    y: 0
    width: 6.9 * root.u
    height: 7.4 * root.u
    radius: width / 2
    color: root.body
  }

  // Beak: the glyph's cut-out, a flat-topped wedge pointing down.
  Shape {
    width: root.width
    height: root.height
    preferredRendererType: Shape.CurveRenderer

    ShapePath {
      fillColor: root.cutout
      strokeColor: "transparent"

      startX: 5.4 * root.u
      startY: 4.0 * root.u
      PathLine { x: 9.6 * root.u; y: 4.0 * root.u }
      PathLine { x: 7.5 * root.u; y: 5.9 * root.u }
      PathLine { x: 5.4 * root.u; y: 4.0 * root.u }
    }
  }
}
