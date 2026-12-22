import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import "../euikit"

SettingsPage {
    id: page
    title: "跳过服务器"
    subtitle: "默认自动选择最快节点。点击下方节点卡片可手动指定服务器，保存后从下一个视频生效。"
    readonly property var periods: [0, 1, 3, 7, 30, -1]
    readonly property var stacks: ["", "All", "IPv4", "IPv6"]
    property int filterIndex: 0
    readonly property int filteredCount: filtered.length
    property var info: ({})
    readonly property var active: info.current || ({})
    readonly property var nodes: info.nodes || []
    readonly property bool busy: !!info.job
    readonly property bool manual: mode.currentIndex === 1
    readonly property var filtered: nodes.filter(n => !filterIndex || n.ipStack === stacks[filterIndex])

    // Live updates intentionally do not touch the form: a test can finish while typing.
    function updateState() {
        if (bridge) info = bridge.pageData("sponsorServers") || ({})
    }
    function load() {
        updateState()
        mode.currentIndex = info.mode === "manual" ? 1 : 0
        period.currentIndex = periods.indexOf(info.period) < 0 ? 3 : periods.indexOf(info.period)
        address.text = info.url || ""
    }
    function save() {
        if (bridge) report(bridge.saveSponsorServers({mode: manual ? "manual" : "auto",
            period: periods[period.currentIndex], url: address.text.trim()}))
    }
    function choose(url) {
        mode.currentIndex = 1
        address.text = url
        statusOk = true
        statusText = "已选中节点，保存后生效"
        contentY = 0
    }
    function feedback(r) {
        statusOk = r.ok
        statusText = r.msg
    }
    function copy(url) {
        bridge.copyServerAddress(url)
        saved("已复制服务器地址")
    }
    function label(node) {
        var tags = []
        if (node.role) tags.push(node.role === "primary" ? "主站" : "镜像")
        if (node.ipStack) tags.push(node.ipStack === "All" ? "双栈" : node.ipStack === "Unknown" ? "协议未知" : node.ipStack)
        if (node.region) tags.push(node.region)
        var service = ({"read-write":"可读写", "read-only":"只读", "upstream-first":"上游优先"})[node.mode]
        if (service) tags.push(service)
        if (node.provider) tags.push(node.provider)
        return tags.join(" · ")
    }
    function counts(i) {
        var entries = nodes.filter(n => !i || n.ipStack === stacks[i])
        return entries.filter(n => n.status === "ok").length + "/" + entries.length
    }
    function millis(v) { return typeof v === "number" ? v + " ms" : "—" }
    function metric(n) {
        if (n.status === "testing") return "测速中…"
        if (n.status === "fail") return n.error || "不可用"
        return n.status === "ok" ? millis(n.latency) : "未测速"
    }
    function tint(n) {
        return n.status === "ok" ? SettingsTheme.ok : n.status === "fail" ? SettingsTheme.danger :
               n.status === "testing" ? SettingsTheme.accent : SettingsTheme.text2
    }
    Component.onCompleted: load()
    Connections {
        target: page.bridge || null
        ignoreUnknownSignals: true
        function onServerStateChanged() { if (page.visible) page.updateState() }
    }

    component Line: Text {
        Layout.fillWidth: true
        Layout.minimumWidth: 0
        color: SettingsTheme.text
        font.pixelSize: SettingsTheme.bodySize
        textFormat: Text.PlainText
        elide: Text.ElideRight
        HoverHandler { id: hover }
        ToolTip.visible: truncated && hover.hovered
        ToolTip.delay: 450
        ToolTip.text: text.replace(/&/g, "&amp;").replace(/</g, "&lt;")
    }
    component Note: Line {
        font.pixelSize: 12
        color: SettingsTheme.text2
    }
    component Card: ESpringCard {
        Layout.fillWidth: true
        Layout.minimumWidth: 0
        hoverLift: false
        cardColor: SettingsTheme.card
        borderColor: SettingsTheme.stroke
    }
    Card {
        RowLayout {
            Layout.fillWidth: true
            Line { text: "服务器选择"; font.weight: Font.DemiBold }
            SettingsComboBox {
                id: mode
                objectName: "serverMode"
                model: ["自动选择最快节点", "手动指定服务器"]
                onActivated: page.statusText = ""
            }
        }
        RowLayout {
            visible: page.manual
            Layout.fillWidth: true
            TextField {
                id: address
                objectName: "serverAddress"
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                placeholderText: "https://服务器地址"
                selectByMouse: true
                onTextEdited: page.statusText = ""
            }
            ESpringButton {
                text: "测试连接"
                enabled: !page.busy && address.text.trim() !== ""
                onClicked: page.feedback(page.bridge.testServer(address.text.trim()))
            }
        }
        Note { visible: page.manual; text: "指定节点失效时临时使用备用节点，下次播放仍优先尝试指定地址。" }
        RowLayout {
            Layout.fillWidth: true
            Line { text: "自动测速周期" }
            SettingsComboBox {
                id: period
                objectName: "serverPeriod"
                model: ["每次启动", "每天一次", "每 3 天一次", "每周一次", "每 30 天一次", "仅手动"]
                onActivated: page.statusText = ""
            }
        }
        RowLayout {
            Layout.fillWidth: true
            ColumnLayout {
                Layout.fillWidth: true
                spacing: 3
                Note { text: "上次成功测速　" + (page.info.last || "尚未测速") }
                Note { text: "下次自动测速　" + (page.info.nextTest || "—") }
            }
            ESpringButton {
                objectName: "testAllServers"
                text: page.info.job === "all" ? (page.info.total ? "正在测速 " + page.info.done + "/" + page.info.total : "正在刷新清单…") : "测试全部节点"
                enabled: !page.busy
                onClicked: page.feedback(page.bridge.testAllServers())
            }
        }
        Note {
            visible: !!page.info.message
            text: page.info.message || ""
            wrapMode: Text.WrapAnywhere
            maximumLineCount: 2
        }
    }
    PageActions {
        Layout.fillWidth: true
        status: page.statusText
        statusOk: page.statusOk
        onPrimaryClicked: page.save()
    }
    Card {
        borderColor: page.active.status === "ok" ? SettingsTheme.ok : SettingsTheme.stroke
        RowLayout {
            Layout.fillWidth: true
            Line {
                text: "当前使用  ·  " + (page.info.temporary ? "临时备用" : page.info.mode === "manual" ? "手动指定" :
                      page.info.stale ? "上次可用" : page.info.best ? "自动最快" : "自动选择")
                font.weight: Font.DemiBold
            }
            Text {
                font.pixelSize: 15; font.weight: Font.DemiBold
                text: page.active.url ? page.metric(page.active) : "无可用节点"
                color: page.tint(page.active)
            }
        }
        RowLayout {
            Layout.fillWidth: true
            ColumnLayout {
                Layout.fillWidth: true
                spacing: 4
                Line { text: page.active.url || "请刷新节点列表"; font.weight: Font.DemiBold; font.pixelSize: 15 }
                Note { visible: text !== ""; text: page.label(page.active) }
            }
            ESpringButton { text: "复制地址"; enabled: !!page.active.url; onClicked: page.copy(page.active.url) }
        }
        Note { text: "服务检测  " + page.millis(page.active.ready) + "　　 片段查询  " + page.millis(page.active.latency) }
        Note {
            visible: page.info.mode === "manual" && !!page.info.best
            text: "推荐最快　" + (page.info.best || "")
            color: SettingsTheme.accent
        }
    }
    RowLayout {
        Layout.fillWidth: true
        Line { text: "节点列表  (" + page.nodes.length + ")"; font.weight: Font.DemiBold; font.pixelSize: 15 }
        Note {
            horizontalAlignment: Text.AlignRight
            text: (page.info.source || "") + " · " + (page.info.updatedAt || "暂无日期")
        }
        ESpringButton {
            text: page.info.job === "refresh" ? "刷新中…" : "刷新清单"
            enabled: !page.busy
            onClicked: page.feedback(page.bridge.refreshServerList())
        }
    }
    RowLayout {
        Layout.fillWidth: true
        spacing: 6
        Repeater {
            model: ["全部", "双栈", "IPv4", "IPv6"]
            ESpringButton {
                required property int index
                required property string modelData
                text: modelData + "  " + page.counts(index)
                highlighted: page.filterIndex === index
                onClicked: page.filterIndex = index
            }
        }
        Note { text: "可用 / 总数"; horizontalAlignment: Text.AlignRight }
    }
    Note { visible: !page.filtered.length; text: "此筛选条件下没有节点" }
    Repeater {
        model: page.filtered
        Card {
            required property var modelData
            readonly property var node: modelData
            readonly property bool current: page.active.url === node.url
            readonly property bool selected: page.manual && address.text.trim() === node.url
            objectName: "serverNode:" + node.url
            clickable: true
            onClicked: page.choose(node.url)
            activeFocusOnTab: true
            Keys.onReturnPressed: page.choose(node.url)
            Keys.onSpacePressed: page.choose(node.url)
            Accessible.role: Accessible.Button
            Accessible.name: "选择服务器 " + node.url
            Accessible.onPressAction: page.choose(node.url)
            entrance: false
            padding: 12
            borderColor: selected || activeFocus || (current && !page.manual) ? SettingsTheme.accent : SettingsTheme.stroke
            RowLayout {
                Layout.fillWidth: true
                Line {
                    text: node.url
                    font.weight: Font.DemiBold
                    color: current ? SettingsTheme.accent : SettingsTheme.text
                }
                Text { text: page.metric(node); color: page.tint(node); font.weight: Font.DemiBold; font.pixelSize: 13 }
            }
            Note { text: page.label(node) }
            RowLayout {
                Layout.fillWidth: true
                Note {
                    text: (current ? "使用中　" : selected ? "已选中　" : "") + "服务 " + page.millis(node.ready) + "　片段 " + page.millis(node.latency)
                }
                ESpringButton { text: "重测"; enabled: !page.busy; onClicked: page.feedback(page.bridge.testServer(node.url)) }
                ESpringButton { text: "复制"; onClicked: page.copy(node.url) }
            }
        }
    }
}
