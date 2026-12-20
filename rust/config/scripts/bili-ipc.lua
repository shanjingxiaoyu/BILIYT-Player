-- bili-ipc.lua — BiliYTPlayer 切集快捷键转发（跨平台 IPC client-message 版）
-- 组合键切集：Ctrl+← 上一集 / Ctrl+→ 下一集（不占用裸方向键，避免与 seek 冲突）
-- 通过 script-message 向外部 IPC 客户端发送 client-message 事件：
--   {"event":"client-message","args":["bili-nav","prev"]}
--   {"event":"client-message","args":["bili-nav","next"]}
-- 零磁盘信号文件、零轮询。

local function nav(dir)
    mp.commandv("script-message", "bili-nav", dir)
end

mp.add_key_binding("Ctrl+Left", "bili-prev-episode", function() nav("prev") end)
mp.add_key_binding("Ctrl+Right", "bili-next-episode", function() nav("next") end)

mp.osd_message("BiliYTPlayer: Ctrl+← 上一集 / Ctrl+→ 下一集", 2)
