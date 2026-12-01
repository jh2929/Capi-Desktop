import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Services.Mpris
import qs.Commons
import qs.Commons as Commons
import qs.Ui

Panel {
  id: root
  moduleName: "capi.player"
  ipcTarget: "capi.player"

  property int activePort: 0
  property bool capiRunning: false
  property bool isPlaying: false
  property string trackId: ""
  property string trackTitle: ""
  property string trackArtist: ""
  property string trackAlbum: ""
  property real durationSecs: 0
  property real positionSecs: 0
  property real volumeLevel: 0.8
  property bool muted: false
  property bool shuffle: false
  property string repeatMode: "none"
  property bool isFavorite: false

  property int cursorIndex: 1
  property bool cursorActive: false
  readonly property bool showBarTitle: setting("showTitle", true) === true

  property bool searchOpen: false
  property bool searching: false
  property string searchError: ""
  property var searchResults: []
  property string lastSearchedQuery: ""
  property string pendingSearchQuery: ""
  property string activeSearchText: ""
  property int searchResultCursor: -1

  readonly property var mprisFallbackPlayer: {
    var list = Mpris.players ? Mpris.players.values : []
    var fallback = null
    for (var i = 0; i < list.length; i++) {
      var p = list[i]
      if (!p) continue
      var idStr = String(p.identity || p.desktopEntry || p.dbusName || "").toLowerCase()
      if (idStr.indexOf("capi") >= 0 || idStr.indexOf("webkit") >= 0) {
        if (p.isPlaying) return p
        if (!fallback && (p.trackTitle || p.trackArtist)) fallback = p
      }
    }
    return fallback
  }

  readonly property real progressFraction: {
    if (durationSecs <= 0) return 0
    return Math.max(0, Math.min(1, positionSecs / durationSecs))
  }

  readonly property string statusText: {
    if (!capiRunning) return "CAPI DESCONECTADO"
    if (trackTitle === "") return "SIN REPRODUCCIÓN"
    return isPlaying ? "REPRODUCIENDO" : "PAUSADO"
  }

  function formatTime(secs) {
    var total = Math.max(0, Math.floor(Number(secs) || 0))
    var mins = Math.floor(total / 60)
    var rem = total % 60
    return mins + ":" + (rem < 10 ? "0" + rem : "" + rem)
  }

  function applyPlayerPayload(data) {
    if (!data || typeof data !== "object") return
    root.capiRunning = true
    root.isPlaying = !!data.is_playing
    root.trackId = String(data.track_id || "")
    root.trackTitle = String(data.title || "")
    root.trackArtist = String(data.artist || "")
    root.trackAlbum = String(data.album || "")
    root.durationSecs = Number(data.duration || 0)
    root.positionSecs = Number(data.position || 0)
    root.volumeLevel = Number(data.volume !== undefined ? data.volume : 0.8)
    root.muted = !!data.muted
    root.shuffle = !!data.shuffle
    root.repeatMode = String(data.repeat || "none")
    root.isFavorite = !!data.is_favorite
  }

  function syncFromMprisFallback() {
    var p = root.mprisFallbackPlayer
    if (!p) return false
    root.capiRunning = true
    root.isPlaying = !!p.isPlaying
    root.trackTitle = String(p.trackTitle || "")
    root.trackArtist = String(p.trackArtist || "")
    root.trackAlbum = String(p.trackAlbum || "")
    root.durationSecs = Number(p.length || 0)
    root.positionSecs = Number(p.position || 0)
    return true
  }

  function fetchState() {
    if (!pollProc.running) pollProc.running = true
  }

  function sendControl(action, value) {
    if (!root.capiRunning || root.activePort <= 0) {
      var mpris = root.mprisFallbackPlayer
      if (mpris) {
        if (action === "play-pause" && mpris.canTogglePlaying) { mpris.togglePlaying(); return }
        if (action === "next" && mpris.canGoNext) { mpris.next(); return }
        if (action === "prev" && mpris.canGoPrevious) { mpris.previous(); return }
      }
      if (action === "show-window" || action === "play-pause") {
        launchOrFocusCapi()
      }
      return
    }

    if (action === "play-pause") root.isPlaying = !root.isPlaying
    else if (action === "toggle-favorite") root.isFavorite = !root.isFavorite
    else if (action === "toggle-shuffle") root.shuffle = !root.shuffle
    else if (action === "seek" && typeof value === "number") root.positionSecs = value

    var body = JSON.stringify({ action: action, value: value === undefined ? null : value })
    controlProc.command = [
      "curl", "-sS", "--max-time", "1",
      "-X", "POST",
      "-H", "Content-Type: application/json",
      "-d", body,
      "http://127.0.0.1:" + root.activePort + "/api/control"
    ]
    controlProc.running = true
  }

  function launchOrFocusCapi() {
    Quickshell.execDetached([
      "sh", "-c",
      "gtk-launch Capi.desktop >/dev/null 2>&1 || /home/emixdy/.local/bin/capi >/dev/null 2>&1 || capi-desktop >/dev/null 2>&1 &"
    ])
    root.close()
  }

  function triggerButtonByIndex(idx) {
    if (idx === 0) sendControl("prev")
    else if (idx === 1) sendControl("play-pause")
    else if (idx === 2) sendControl("next")
    else if (idx === 3) sendControl("toggle-favorite")
    else if (idx === 4) sendControl("toggle-shuffle")
    else if (idx === 5) launchOrFocusCapi()
    else if (idx === 6) toggleSearch()
  }

  function toggleSearch() {
    root.searchOpen = !root.searchOpen
    if (!root.searchOpen && panel.loadedContent) {
      Qt.callLater(function() { if (panel.loadedContent) panel.loadedContent.forceActiveFocus() })
    }
  }

  function runSearch(query) {
    var trimmed = String(query || "").trim()
    if (!trimmed) {
      root.searching = false
      root.searchError = ""
      root.searchResults = []
      root.lastSearchedQuery = ""
      root.pendingSearchQuery = ""
      root.searchResultCursor = -1
      return
    }
    if (searchProc.running) {
      root.pendingSearchQuery = trimmed
      return
    }
    root.pendingSearchQuery = ""
    root.searching = true
    root.searchError = ""
    root.lastSearchedQuery = trimmed
    var payload = JSON.stringify({ query: trimmed, limit: 8 })
    var portHint = root.activePort > 0 ? String(root.activePort) : ""
    searchProc.command = [
      "sh", "-c",
      "port=\"$1\"; body=\"$2\"; if [ -z \"$port\" ]; then for p in 19840 19841 19842 19843 19844 19845; do out=$(curl -s --max-time 0.25 http://127.0.0.1:$p/api/player 2>/dev/null); case \"$out\" in *'\"running\":true'*) port=\"$p\"; break;; esac; done; fi; if [ -z \"$port\" ]; then echo '{\"ok\":false,\"error\":\"Capi no está activo\",\"tracks\":[]}'; exit 0; fi; curl -sS --max-time 8 -X POST -H 'Content-Type: application/json' -d \"$body\" \"http://127.0.0.1:$port/api/search\" || echo '{\"ok\":false,\"error\":\"No se pudo conectar con Capi\",\"tracks\":[]}'",
      "sh", portHint, payload
    ]
    searchProc.running = true
  }

  function playSearchedTrack(track) {
    if (!track || !track.id) return
    root.capiRunning = true
    root.trackId = String(track.id || "")
    root.trackTitle = String(track.title || "")
    root.trackArtist = String(track.artist || "")
    root.trackAlbum = String(track.album || "")
    root.durationSecs = Number(track.duration || 0)
    root.positionSecs = 0
    root.isPlaying = true
    root.sendControl("play-track", track)
    postPlayTimer.restart()
  }

  Process {
    id: pollProc
    command: [
      "sh", "-c",
      "best=''; for p in 19840 19841 19842 19843 19844 19845; do out=$(curl -s --max-time 0.25 http://127.0.0.1:$p/api/player 2>/dev/null); case \"$out\" in *'\"running\":true'*) case \"$out\" in *'\"is_playing\":true'*) printf '%s\\t%s\\n' \"$p\" \"$out\"; exit 0;; esac; if [ -z \"$best\" ]; then best=\"$p\t$out\"; fi; case \"$out\" in *'\"track_id\":\"\"'*) ;; *) best=\"$p\t$out\";; esac;; esac; done; [ -n \"$best\" ] && printf '%b\\n' \"$best\""
    ]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var raw = String(text || "").trim()
        if (!raw) {
          root.activePort = 0
          if (!root.syncFromMprisFallback()) {
            root.capiRunning = false
            root.isPlaying = false
            root.trackId = ""
            root.trackTitle = ""
            root.trackArtist = ""
            root.trackAlbum = ""
            root.durationSecs = 0
            root.positionSecs = 0
          }
          return
        }
        var tabIdx = raw.indexOf("\t")
        if (tabIdx <= 0) return
        var portNum = parseInt(raw.substring(0, tabIdx), 10)
        var jsonStr = raw.substring(tabIdx + 1)
        try {
          var parsed = JSON.parse(jsonStr)
          if (parsed && parsed.running === true) {
            root.activePort = portNum
            root.applyPlayerPayload(parsed)
          }
        } catch (e) {}
      }
    }
  }

  Process {
    id: controlProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var raw = String(text || "").trim()
        if (!raw) return
        try {
          var parsed = JSON.parse(raw)
          if (parsed && parsed.player && parsed.player.running === true) {
            root.applyPlayerPayload(parsed.player)
          }
        } catch (e) {}
      }
    }
  }

  Process {
    id: searchProc
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        var raw = String(text || "").trim()
        root.searching = false
        if (!raw) {
          root.searchError = "Sin respuesta de Capi"
          root.searchResults = []
        } else {
          try {
            var parsed = JSON.parse(raw)
            if (parsed && parsed.ok) {
              var tracks = Array.isArray(parsed.tracks) ? parsed.tracks : []
              root.searchResults = tracks
              root.searchError = ""
              root.searchResultCursor = tracks.length > 0 ? 0 : -1
            } else {
              root.searchError = String((parsed && parsed.error) || "Error al buscar")
              root.searchResults = []
              root.searchResultCursor = -1
            }
          } catch (e) {
            root.searchError = "Error al leer resultados"
            root.searchResults = []
            root.searchResultCursor = -1
          }
        }
        if (root.pendingSearchQuery !== "") {
          var nextQ = root.pendingSearchQuery
          root.pendingSearchQuery = ""
          root.runSearch(nextQ)
        }
      }
    }
  }

  onOpenedChanged: {
    if (opened) {
      cursorActive = false
      cursorIndex = 1
      fetchState()
    } else {
      root.searchOpen = false
      root.searching = false
      root.searchResultCursor = -1
      searchDebounceTimer.stop()
    }
  }

  Timer {
    id: searchDebounceTimer
    interval: 420
    repeat: false
    onTriggered: {
      if (root.searchOpen && root.activeSearchText.trim().length >= 2) {
        root.runSearch(root.activeSearchText)
      }
    }
  }

  Timer {
    id: postPlayTimer
    interval: 750
    repeat: false
    onTriggered: root.fetchState()
  }

  Component.onCompleted: fetchState()

  Timer {
    interval: root.opened ? 850 : 1800
    running: true
    repeat: true
    onTriggered: root.fetchState()
  }

  Timer {
    interval: 1000
    running: root.capiRunning && root.isPlaying && root.durationSecs > 0
    repeat: true
    onTriggered: {
      if (root.positionSecs < root.durationSecs) {
        root.positionSecs = Math.min(root.durationSecs, root.positionSecs + 1)
      }
    }
  }

  FontMetrics {
    id: labelMetricsBar
    font.family: root.bar ? root.bar.fontFamily : Style.font.family
    font.pixelSize: Style.bar.iconFont
  }

  readonly property string barLabelText: {
    if (!root.showBarTitle || root.vertical || !root.capiRunning || root.trackTitle === "") return ""
    var t = root.trackTitle
    return t.length > 16 ? t.slice(0, 15) + "…" : t
  }

  readonly property real barSlotSize: {
    if (root.vertical || barLabelText === "") return Style.bar.iconSlot
    return Math.min(Style.space(185), Style.bar.iconSlot + labelMetricsBar.advanceWidth(barLabelText) + Style.space(10))
  }

  implicitWidth: barButton.implicitWidth
  implicitHeight: barButton.implicitHeight

  BarIconButton {
    id: barButton
    anchors.fill: parent
    bar: root.bar
    iconComponent: Component {
      Item {
        CapiIcon {
          x: (parent.width - width) / 2
          y: (parent.height - height) / 2
          iconSize: barButton.iconSize
          color: root.barForeground
          opacity: root.capiRunning ? 1.0 : 0.72
        }
      }
    }
    labelText: root.barLabelText
    slotSize: root.barSlotSize
    tooltipText: root.capiRunning
      ? (root.trackTitle !== ""
          ? ("Capi: " + root.trackTitle + (root.trackArtist ? " — " + root.trackArtist : ""))
          : "Capi Music (Click: abrir controles)")
      : "Capi Music (Click: abrir)"
    onPressed: function(b) {
      if (b === Qt.RightButton || b === Qt.MiddleButton) root.sendControl("play-pause")
      else root.toggle()
    }
  }

  KeyboardPanel {
    id: panel
    anchorItem: barButton
    owner: root
    bar: root.bar
    open: root.opened
    focusTarget: panel.loadedContent
    contentWidth: panel.fittedContentWidth(Style.space(380))
    contentHeight: panel.fittedContentHeight(panel.loadedContentHeight)

    content: PanelKeyCatcher {
      id: keyCatcher
      anchors.fill: parent
      implicitHeight: column.implicitHeight

      onMoveRequested: function(dx, dy) {
        if (!root.cursorActive) { root.cursorActive = true; return }
        var next = root.cursorIndex
        if (dx !== 0) {
          if (next === 6) next = 6
          else next = Math.max(0, Math.min(5, next + dx))
        } else if (dy !== 0) {
          if (dy < 0 && next >= 0 && next <= 2) next = 6
          else if (dy > 0 && next === 6) next = 1
          else next = Math.max(0, Math.min(5, next + (dy > 0 ? 3 : -3)))
        }
        root.cursorIndex = next
      }
      onActivateRequested: {
        if (root.cursorActive) root.triggerButtonByIndex(root.cursorIndex)
        else root.sendControl("play-pause")
      }
      onCloseRequested: {
        if (root.searchOpen) root.toggleSearch()
        else root.close()
      }
      onTabRequested: function(direction) { root.switchPanel(direction) }

      Keys.onPressed: function(event) {
        if (event.text === "/" && !root.searchOpen) {
          root.toggleSearch()
          event.accepted = true
        }
      }

      Column {
        id: column
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.top: parent.top
        spacing: Style.space(14)

        // ---------- Hero: Capi vector logo · track title / status · timer ----------
        Item {
          width: parent.width
          implicitHeight: Math.max(heroIcon.implicitHeight, heroLabels.implicitHeight, heroTime.implicitHeight)

          CapiIcon {
            id: heroIcon
            iconSize: Style.font.display
            color: root.isPlaying ? Commons.Color.accent : (root.bar ? root.bar.foreground : Commons.Color.foreground)
            opacity: root.capiRunning ? 1.0 : 0.72
            anchors.left: parent.left
            anchors.verticalCenter: parent.verticalCenter

            Behavior on color { ColorAnimation { duration: Style.duration(200) } }
          }

          Column {
            id: heroLabels
            anchors.left: heroIcon.right
            anchors.leftMargin: Style.space(14)
            anchors.right: heroTime.left
            anchors.rightMargin: Style.space(10)
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(2)

            Text {
              text: root.trackTitle !== "" ? root.trackTitle : "Capi Music"
              textFormat: Text.PlainText
              color: root.bar.foreground
              font.family: root.bar.fontFamily
              font.pixelSize: Style.font.title
              font.bold: true
              elide: Text.ElideRight
              width: parent.width
            }

            Text {
              textFormat: Text.PlainText
              text: root.statusText
              color: Qt.darker(root.bar.foreground, 1.4)
              font.family: root.bar.fontFamily
              font.pixelSize: Style.font.caption
              font.bold: true
              font.letterSpacing: 1.2
              elide: Text.ElideRight
              width: parent.width
            }
          }

          Text {
            id: heroTime
            textFormat: Text.PlainText
            text: root.durationSecs > 0 ? root.formatTime(root.positionSecs) : (root.capiRunning ? "—" : "OFF")
            color: root.bar.foreground
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.displayLarge
            font.bold: true
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter

            Behavior on color { ColorAnimation { duration: Style.duration(200) } }
          }
        }

        // ---------- Track progress bar (clickable seek) ----------
        Item {
          width: parent.width
          implicitHeight: Style.space(8)

          Rectangle {
            id: barTrack
            anchors.fill: parent
            radius: height / 2
            color: Qt.rgba(root.bar.foreground.r, root.bar.foreground.g, root.bar.foreground.b, 0.12)
          }

          Rectangle {
            id: barFill
            anchors.left: barTrack.left
            anchors.verticalCenter: barTrack.verticalCenter
            height: barTrack.height
            radius: barTrack.radius
            color: root.bar.foreground
            width: root.durationSecs > 0
              ? Math.max(barTrack.height, barTrack.width * root.progressFraction)
              : barTrack.height

            Behavior on width { NumberAnimation { duration: Style.duration(240); easing.type: Easing.OutCubic } }
          }

          MouseArea {
            anchors.fill: parent
            cursorShape: root.durationSecs > 0 ? Qt.PointingHandCursor : Qt.ArrowCursor
            onClicked: function(mouse) {
              if (root.durationSecs <= 0 || width <= 0) return
              var ratio = Math.max(0, Math.min(1, mouse.x / width))
              root.sendControl("seek", ratio * root.durationSecs)
            }
          }
        }

        // ---------- Track stats (2 columns matching Omarchy Power panel) ----------
        Row {
          width: parent.width
          spacing: Style.space(20)

          Column {
            width: (parent.width - parent.spacing) / 2
            spacing: Style.spacing.labelGap
            InfoPair { label: "Artista"; value: root.trackArtist || "—" }
            InfoPair { label: "Álbum"; value: root.trackAlbum || "—" }
          }

          Column {
            width: (parent.width - parent.spacing) / 2
            spacing: Style.spacing.labelGap
            InfoPair {
              label: "Duración"
              value: root.durationSecs > 0 ? root.formatTime(root.durationSecs) : "—"
            }
            InfoPair {
              label: "Volumen"
              value: !root.capiRunning ? "-" : (root.muted ? "Silencio" : Math.round(root.volumeLevel * 100) + "%")
            }
          }
        }

        PanelSeparator {
          foreground: root.bar.foreground
        }

        // ---------- Playback Controls ----------
        Column {
          width: parent.width
          spacing: Style.space(8)

          Item {
            width: parent.width
            implicitHeight: Math.max(controlsHeader.implicitHeight, searchToggleButton.implicitHeight)

            PanelSectionHeader {
              id: controlsHeader
              anchors.left: parent.left
              anchors.verticalCenter: parent.verticalCenter
              text: "CONTROLES DE REPRODUCCIÓN"
              foreground: root.bar.foreground
              fontFamily: root.bar.fontFamily
            }

            Button {
              id: searchToggleButton
              anchors.right: parent.right
              anchors.verticalCenter: parent.verticalCenter
              iconText: "󰍉"
              iconSize: Style.font.body
              text: root.searchOpen ? "Cerrar" : "Buscar"
              fontSize: Style.font.caption
              foreground: root.bar.foreground
              fontFamily: root.bar.fontFamily
              horizontalPadding: Style.space(8)
              verticalPadding: Style.space(3)
              bordered: true
              active: root.searchOpen
              tooltipText: root.searchOpen ? "Ocultar búsqueda (Esc)" : "Buscar canciones (/)"
              hasCursor: root.cursorActive && root.cursorIndex === 6
              onClicked: root.toggleSearch()
              onHovered: function(h) { if (h) { root.cursorActive = true; root.cursorIndex = 6 } }
            }
          }

          Row {
            id: transportRow
            width: parent.width
            spacing: Style.space(6)
            readonly property real cellWidth: (width - spacing * 2) / 3

            Button {
              width: transportRow.cellWidth
              iconText: "󰒮"
              iconSize: Style.font.title
              text: "Anterior"
              fontSize: Style.font.bodySmall
              foreground: root.bar.foreground
              fontFamily: root.bar.fontFamily
              horizontalPadding: Style.spacing.controlPaddingX
              verticalPadding: Style.spacing.controlPaddingY + Style.space(2)
              bordered: true
              hasCursor: root.cursorActive && root.cursorIndex === 0
              onClicked: root.sendControl("prev")
              onHovered: function(h) { if (h) { root.cursorActive = true; root.cursorIndex = 0 } }
            }

            Button {
              width: transportRow.cellWidth
              iconText: root.isPlaying ? "󰏤" : "󰐊"
              iconSize: Style.font.title
              text: root.isPlaying ? "Pausar" : "Reproducir"
              fontSize: Style.font.bodySmall
              foreground: root.bar.foreground
              fontFamily: root.bar.fontFamily
              horizontalPadding: Style.spacing.controlPaddingX
              verticalPadding: Style.spacing.controlPaddingY + Style.space(2)
              bordered: true
              active: root.isPlaying
              hasCursor: root.cursorActive && root.cursorIndex === 1
              onClicked: root.sendControl("play-pause")
              onHovered: function(h) { if (h) { root.cursorActive = true; root.cursorIndex = 1 } }
            }

            Button {
              width: transportRow.cellWidth
              iconText: "󰒭"
              iconSize: Style.font.title
              text: "Siguiente"
              fontSize: Style.font.bodySmall
              foreground: root.bar.foreground
              fontFamily: root.bar.fontFamily
              horizontalPadding: Style.spacing.controlPaddingX
              verticalPadding: Style.spacing.controlPaddingY + Style.space(2)
              bordered: true
              hasCursor: root.cursorActive && root.cursorIndex === 2
              onClicked: root.sendControl("next")
              onHovered: function(h) { if (h) { root.cursorActive = true; root.cursorIndex = 2 } }
            }
          }

          Row {
            id: extrasRow
            width: parent.width
            spacing: Style.space(6)
            readonly property real cellWidth: (width - spacing * 2) / 3

            Button {
              width: extrasRow.cellWidth
              iconText: root.isFavorite ? "󰋑" : "󰋕"
              iconSize: Style.font.title
              text: "Favorito"
              fontSize: Style.font.bodySmall
              foreground: root.bar.foreground
              fontFamily: root.bar.fontFamily
              horizontalPadding: Style.spacing.controlPaddingX
              verticalPadding: Style.spacing.controlPaddingY + Style.space(2)
              bordered: true
              active: root.isFavorite
              hasCursor: root.cursorActive && root.cursorIndex === 3
              onClicked: root.sendControl("toggle-favorite")
              onHovered: function(h) { if (h) { root.cursorActive = true; root.cursorIndex = 3 } }
            }

            Button {
              width: extrasRow.cellWidth
              iconText: "󰒟"
              iconSize: Style.font.title
              text: "Aleatorio"
              fontSize: Style.font.bodySmall
              foreground: root.bar.foreground
              fontFamily: root.bar.fontFamily
              horizontalPadding: Style.spacing.controlPaddingX
              verticalPadding: Style.spacing.controlPaddingY + Style.space(2)
              bordered: true
              active: root.shuffle
              hasCursor: root.cursorActive && root.cursorIndex === 4
              onClicked: root.sendControl("toggle-shuffle")
              onHovered: function(h) { if (h) { root.cursorActive = true; root.cursorIndex = 4 } }
            }

            Button {
              width: extrasRow.cellWidth
              iconText: "󰖯"
              iconSize: Style.font.title
              text: "Abrir Capi"
              fontSize: Style.font.bodySmall
              foreground: root.bar.foreground
              fontFamily: root.bar.fontFamily
              horizontalPadding: Style.spacing.controlPaddingX
              verticalPadding: Style.spacing.controlPaddingY + Style.space(2)
              bordered: true
              hasCursor: root.cursorActive && root.cursorIndex === 5
              onClicked: root.launchOrFocusCapi()
              onHovered: function(h) { if (h) { root.cursorActive = true; root.cursorIndex = 5 } }
            }
          }
        }

        PanelSeparator {
          visible: root.searchOpen
          foreground: root.bar.foreground
        }

        // ---------- Inline Song Search ----------
        Column {
          id: searchSection
          visible: root.searchOpen
          width: parent.width
          spacing: Style.space(8)

          Row {
            id: searchBarRow
            width: parent.width
            spacing: Style.space(6)

            TextField {
              id: searchInput
              width: parent.width - searchGoBtn.width - parent.spacing
              foreground: root.bar.foreground
              font.family: root.bar.fontFamily
              font.pixelSize: Style.font.bodySmall
              placeholderText: "Buscar canción o artista..."
              verticalPadding: Style.space(6)
              onVisibleChanged: {
                if (visible) {
                  Qt.callLater(function() { searchInput.forceActiveFocus() })
                }
              }
              onTextChanged: {
                root.activeSearchText = text
                var t = text.trim()
                if (t.length === 0) {
                  searchDebounceTimer.stop()
                  root.searchResults = []
                  root.searchError = ""
                  root.lastSearchedQuery = ""
                  root.searchResultCursor = -1
                } else if (t.length >= 2) {
                  searchDebounceTimer.restart()
                }
              }
              onAccepted: {
                searchDebounceTimer.stop()
                if (root.searchResultCursor >= 0 && text.trim() === root.lastSearchedQuery && root.searchResults.length > 0) {
                  root.playSearchedTrack(root.searchResults[root.searchResultCursor])
                } else {
                  root.runSearch(text)
                }
              }
              Keys.onPressed: function(event) {
                if (event.key === Qt.Key_Down) {
                  if (root.searchResults.length > 0) {
                    root.searchResultCursor = Math.min(root.searchResults.length - 1, root.searchResultCursor + 1)
                  }
                  event.accepted = true
                  return
                }
                if (event.key === Qt.Key_Up) {
                  if (root.searchResultCursor > 0) {
                    root.searchResultCursor = root.searchResultCursor - 1
                  } else {
                    root.searchResultCursor = -1
                  }
                  event.accepted = true
                  return
                }
                if (event.key === Qt.Key_Escape) {
                  if (searchInput.text !== "") {
                    searchInput.text = ""
                  } else {
                    root.toggleSearch()
                  }
                  event.accepted = true
                }
              }
            }

            Button {
              id: searchGoBtn
              anchors.verticalCenter: searchInput.verticalCenter
              iconText: root.searching ? "󰔟" : "󰍉"
              iconSpinning: root.searching
              iconSize: Style.font.title
              foreground: root.bar.foreground
              fontFamily: root.bar.fontFamily
              horizontalPadding: Style.space(10)
              verticalPadding: Style.space(5)
              bordered: true
              tooltipText: "Buscar"
              onClicked: {
                searchDebounceTimer.stop()
                root.runSearch(searchInput.text)
              }
            }
          }

          Text {
            visible: root.searching || root.searchError !== "" || (root.lastSearchedQuery !== "" && root.searchResults.length === 0)
            width: parent.width
            textFormat: Text.PlainText
            text: root.searching
              ? "Buscando canciones..."
              : (root.searchError !== ""
                ? root.searchError
                : ("Sin resultados para \"" + root.lastSearchedQuery + "\""))
            color: root.searchError !== "" ? Commons.Color.urgent : Qt.darker(root.bar.foreground, 1.45)
            font.family: root.bar.fontFamily
            font.pixelSize: Style.font.caption
            elide: Text.ElideRight
          }

          Flickable {
            id: resultsFlick
            visible: root.searchResults.length > 0
            width: parent.width
            height: Math.min(Style.space(220), resultsCol.implicitHeight)
            contentWidth: width
            contentHeight: resultsCol.implicitHeight
            clip: true
            boundsBehavior: Flickable.StopAtBounds

            Column {
              id: resultsCol
              width: resultsFlick.width
              spacing: Style.space(4)

              Repeater {
                model: root.searchResults

                BorderSurface {
                  id: resultCard
                  required property var modelData
                  required property int index

                  readonly property bool isCurrent: root.trackId !== "" && String(modelData.id || "") === root.trackId
                  readonly property bool isHot: resultMouse.containsMouse || root.searchResultCursor === index

                  width: resultsCol.width
                  implicitHeight: resultRow.implicitHeight + Style.space(12)
                  radius: Style.cornerRadius
                  color: Style.controlFill(isCurrent, isHot, root.bar.foreground, Commons.Color.accent)
                  borderSpec: Border.controlSpec(isCurrent ? "selected" : (isHot ? "hover-cursor" : "normal"), root.bar.foreground, Commons.Color.accent)

                  Row {
                    id: resultRow
                    anchors.left: parent.left
                    anchors.right: parent.right
                    anchors.verticalCenter: parent.verticalCenter
                    anchors.leftMargin: Style.space(10)
                    anchors.rightMargin: Style.space(10)
                    spacing: Style.space(8)

                    Text {
                      id: playGlyph
                      anchors.verticalCenter: parent.verticalCenter
                      textFormat: Text.PlainText
                      text: (resultCard.isCurrent && root.isPlaying) ? "󰏤" : "󰐊"
                      color: resultCard.isCurrent ? Commons.Color.accent : root.bar.foreground
                      font.family: root.bar.fontFamily
                      font.pixelSize: Style.font.title
                    }

                    Column {
                      width: Math.max(0, resultRow.width - playGlyph.implicitWidth - durationLbl.implicitWidth - Style.space(16))
                      anchors.verticalCenter: parent.verticalCenter
                      spacing: Style.space(1)

                      Text {
                        width: parent.width
                        textFormat: Text.PlainText
                        text: String(resultCard.modelData.title || "Sin título")
                        color: root.bar.foreground
                        font.family: root.bar.fontFamily
                        font.pixelSize: Style.font.bodySmall
                        font.bold: true
                        elide: Text.ElideRight
                      }

                      Text {
                        width: parent.width
                        textFormat: Text.PlainText
                        text: String(resultCard.modelData.artist || "Artista desconocido")
                        color: Qt.darker(root.bar.foreground, 1.45)
                        font.family: root.bar.fontFamily
                        font.pixelSize: Style.font.caption
                        elide: Text.ElideRight
                      }
                    }

                    Text {
                      id: durationLbl
                      anchors.verticalCenter: parent.verticalCenter
                      textFormat: Text.PlainText
                      text: Number(resultCard.modelData.duration || 0) > 0
                        ? root.formatTime(resultCard.modelData.duration)
                        : ""
                      color: Qt.darker(root.bar.foreground, 1.55)
                      font.family: root.bar.fontFamily
                      font.pixelSize: Style.font.caption
                    }
                  }

                  MouseArea {
                    id: resultMouse
                    anchors.fill: parent
                    hoverEnabled: true
                    cursorShape: Qt.PointingHandCursor
                    onEntered: root.searchResultCursor = resultCard.index
                    onClicked: root.playSearchedTrack(resultCard.modelData)
                  }
                }
              }
            }
          }
        }
      }
    }
  }

  component InfoPair: Row {
    property string label: ""
    property string value: ""

    width: parent.width
    spacing: Style.space(8)

    Text {
      id: pairLbl
      textFormat: Text.PlainText
      text: parent.label
      color: root.bar.foreground
      opacity: 0.6
      font.family: root.bar.fontFamily
      font.pixelSize: Style.font.bodySmall
    }

    Text {
      textFormat: Text.PlainText
      text: parent.value
      color: root.bar.foreground
      font.family: root.bar.fontFamily
      font.pixelSize: Style.font.bodySmall
      horizontalAlignment: Text.AlignRight
      elide: Text.ElideRight
      width: Math.max(0, parent.width - pairLbl.implicitWidth - parent.spacing)
    }
  }
}
