# -*- coding: utf-8 -*-
"""验证「深浅色跟随系统」真的成立（这是 MIGRATION_PROMPT 的验收项）。

要点：Application.styleHints.colorScheme 必须是**可绑定属性**且变化时发信号，
否则 Theme.dark 是死的，切系统主题不刷新就等于没实现。
"""
import os
import sys
from pathlib import Path

os.environ.setdefault("QT_QPA_FONTDIR", r"C:\Windows\Fonts")
if sys.platform == "win32":
    os.environ.setdefault("QT_QPA_PLATFORM", "windows")

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str(ROOT))

from PySide6.QtCore import QUrl, QTimer
from PySide6.QtQml import QQmlApplicationEngine
from PySide6.QtQuickControls2 import QQuickStyle
from PySide6.QtWidgets import QApplication

results = []


def check(name, cond, detail=""):
    results.append((name, bool(cond), detail))
    print(f"[{'PASS' if cond else 'FAIL'}] {name}" + (f"  ({detail})" if detail else ""))


def main():
    QQuickStyle.setStyle("FluentWinUI3")
    app = QApplication(sys.argv[:1])
    app.setQuitOnLastWindowClosed(False)

    hints = app.styleHints()

    # ---- 1. colorScheme 是可比对、可读的 ----
    check("styleHints.colorScheme 可读", hints is not None)
    scheme = hints.colorScheme()
    check("colorScheme 是合法枚举值",
          scheme in (getattr(__import__("PySide6.QtCore", fromlist=["Qt"]).Qt, "ColorScheme").Unknown,
                     getattr(__import__("PySide6.QtCore", fromlist=["Qt"]).Qt, "ColorScheme").Light,
                     getattr(__import__("PySide6.QtCore", fromlist=["Qt"]).Qt, "ColorScheme").Dark),
          str(scheme))

    # ---- 2. 有 colorSchemeChanged 信号（Theme.dark 的绑定靠它刷新）----
    has_sig = hasattr(hints, "colorSchemeChanged")
    check("有 colorSchemeChanged 信号（绑定才会刷新）", has_sig)

    # ---- 3. 该信号真的会 emit（改 colorScheme 触发）----
    from PySide6.QtCore import Qt
    fired = []
    if has_sig:
        hints.colorSchemeChanged.connect(lambda: fired.append(hints.colorScheme()))

    try:
        hints.setColorScheme(Qt.ColorScheme.Dark)
        app.processEvents()
        dark_fired = len(fired) > 0 and hints.colorScheme() == Qt.ColorScheme.Dark
        check("可切到 Dark 且信号触发", dark_fired, f"fired={len(fired)} cs={hints.colorScheme()}")

        if dark_fired:
            # Theme.dark 读的就是它，所以 Theme.dark 也会变
            n_before = len(fired)
            hints.setColorScheme(Qt.ColorScheme.Light)
            app.processEvents()
            check("可切到 Light 且信号再次触发",
                  len(fired) > n_before and hints.colorScheme() == Qt.ColorScheme.Light,
                  f"fired={len(fired)} cs={hints.colorScheme()}")

            # 恢复跟随系统
            hints.setColorScheme(Qt.ColorScheme.Unknown)
            app.processEvents()
            check("Unknown = 恢复跟随系统", hints.colorScheme() != Qt.ColorScheme.Dark, 
                  str(hints.colorScheme()))
    except Exception as e:
        print(f"    [!] 平台不支持写 colorScheme: {e}（Linux/部分平台正常现象）")

    # ---- 4. Theme.dark 在 QML 里真的跟着变 ----
    engine = QQmlApplicationEngine()
    # Match the app's relative imports. Do not pre-load a singleton as a component,
    # or leave temporary QML files in the packaged source tree.
    engine.loadData(b'''import QtQuick
import "."
import "settings"
QtObject {
    property bool isDark: Theme.dark
    property color cardColor: Theme.card
    property bool serverDark: SettingsTheme.dark
    property color serverCard: SettingsTheme.card
}''', QUrl.fromLocalFile(str(ROOT / "ui" / "theme_probe.qml")))
    check("主窗口和设置页主题加载", bool(engine.rootObjects()))
    if engine.rootObjects():
        obj = engine.rootObjects()[-1]
        for color in (Qt.ColorScheme.Dark, Qt.ColorScheme.Light):
            hints.setColorScheme(color)
            app.processEvents()
            expected = color == Qt.ColorScheme.Dark
            check(f"{color.name} 主窗口与设置页同步切换",
                  obj.property("isDark") == obj.property("serverDark") == expected)
            check(f"{color.name} 服务器卡片与主窗口配色一致",
                  obj.property("cardColor") == obj.property("serverCard") and
                  obj.property("serverCard").name() == ("#2b2b2b" if expected else "#ffffff"))
        hints.setColorScheme(Qt.ColorScheme.Unknown)

    n = sum(1 for _, ok_, _ in results if ok_)
    print("\n" + "=" * 66)
    print(f"共 {len(results)} 项，通过 {n} 项")
    print("ALL PASS" if n == len(results) else "FAILED")
    return 0 if n == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
