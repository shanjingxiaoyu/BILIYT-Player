-- ============================================================================
-- BiliYTPlayer — 鼠标/键盘交互脚本（迁移自 config/scripts/click-handler.lua）
--   左键单击 = 暂停/播放（400ms 防抖，等双击判定）
--   左键双击 = 全屏切换（事件驱动压制 dbl 后的 press2 余波 + 0.6s 兜底）
--   → 方向键短按 = 快进 +5 秒；长按(>=300ms) = 2.0x 倍速，松开恢复原倍速
-- 由 mpv --config-dir 自动加载（<config-dir>/scripts/click-handler.lua）
--
-- 注意（红线 14）：不要在 input.conf 里加任何 RIGHT / MBTN_LEFT / MBTN_LEFT_DBL
-- 绑定，否则会屏蔽脚本复杂绑定或导致双触发。
-- 相对于现版仅精简并更新路径说明注释，交互逻辑与阈值完全保持一致。
-- ============================================================================

local CLICK_DELAY = 0.4   -- 单击判定窗口（秒）：须 >= mpv.conf 的 input-doubleclick-time（400ms，对齐 GNOME 系统双击间隔），否则慢双击的第一次点击会先误暂停
local HOLD_DELAY  = 0.3   -- 右键长按判定阈值（秒），须大于 input-ar-delay（默认 0.2s）
local DBL_GUARD   = 0.6   -- 双击余波压制兜底窗口（秒），覆盖 Windows 默认双击间隔 500ms

-- ── 左键：单击暂停 / 双击全屏（防抖 + 事件驱动压制余波）─────────────────────
local click_timer = nil
local suppress_next_press = false
local dbl_guard_timer = nil

local function kill_click_timer()
    if click_timer then
        click_timer:kill()
        click_timer = nil
    end
end

local function clear_dbl_guard()
    if dbl_guard_timer then
        dbl_guard_timer:kill()
        dbl_guard_timer = nil
    end
    suppress_next_press = false
end

mp.add_key_binding("MBTN_LEFT", "click-pause", function()
    -- 双击余波 press2：一律吞掉，不看时间（修偶发误暂停的关键）
    if suppress_next_press then
        clear_dbl_guard()
        return
    end
    kill_click_timer()
    click_timer = mp.add_timeout(CLICK_DELAY, function()
        mp.command("cycle pause")
        click_timer = nil
    end)
end)

mp.add_key_binding("MBTN_LEFT_DBL", "dblclick-fullscreen", function()
    kill_click_timer()  -- 双击：取消本次单击的暂停，直接全屏
    suppress_next_press = true
    if dbl_guard_timer then dbl_guard_timer:kill() end
    dbl_guard_timer = mp.add_timeout(DBL_GUARD, function()
        suppress_next_press = false
        dbl_guard_timer = nil
    end)
    mp.command("cycle fullscreen")
end)

-- ── 右方向键：短按快进 / 长按 2 倍速 ─────────────────────────────────────────
local hold_timer = nil
local boosted = false
local prev_speed = 1.0

local function kill_hold_timer()
    if hold_timer then
        hold_timer:kill()
        hold_timer = nil
    end
end

local function on_right_key(event)
    if event == "down" then
        boosted = false
        kill_hold_timer()
        hold_timer = mp.add_timeout(HOLD_DELAY, function()
            prev_speed = mp.get_property_number("speed", 1.0)
            boosted = true
            mp.set_property_number("speed", 2.0)
            mp.osd_message("▶▶ 2.0x", 0.6)
            hold_timer = nil
        end)
    elseif event == "up" then
        kill_hold_timer()
        if boosted then
            mp.set_property_number("speed", prev_speed)  -- 恢复按下前的倍速
            mp.osd_message(("▶ %.1fx"):format(prev_speed), 0.6)
            boosted = false
        else
            mp.command("seek 5")   -- 短按：快进 5 秒
        end
    end
    -- "repeat"（长按自动重复）与 "press"（IPC keypress 产生）均忽略
end

mp.add_key_binding("RIGHT", "right-hold-speed", function(e) on_right_key(e.event) end, {complex = true})
