local utils = require "mp.utils"

local count, interval, width, height = 0, 0, 0, 0
local path, first, total = "", 0, 0
local safe_first, safe_last = 0, 0
local frames_per_tile = 1
local shown, last_frame, last_x, last_y = false, -1, nil, nil
local asked_edge, asked_miss = false, nil
local pending_thumb = nil
local overlay_id = 46

local function publish_info()
    local ready = total > 0 and interval > 0 and width > 0 and height > 0
    local data = utils.format_json({
        width = width,
        height = height,
        scale_factor = 1,
        disabled = not ready,
        available = ready,
        overlay_id = overlay_id,
    })
    if data then mp.commandv("script-message", "thumbfast-info", data) end
end

local function clear_overlay()
    if shown then mp.commandv("overlay-remove", overlay_id) end
    shown, last_frame, last_x, last_y = false, -1, nil, nil
end

local function clear()
    clear_overlay()
    pending_thumb = nil
end

local function render_thumb(seconds, x, y, allow_request)
    if total <= 0 or not seconds or not x or not y or interval <= 0 or width <= 0 or height <= 0 then
        return
    end
    local absolute = math.max(0, math.min(math.floor(seconds * 1000 / interval), total - 1))
    local frame = absolute - first
    if count <= 0 or path == "" or frame < 0 or frame >= count then
        clear_overlay()
        pending_thumb = { seconds = seconds, x = x, y = y }
        if allow_request then
            local tile = math.floor(absolute / frames_per_tile)
            if asked_miss ~= tile then
                asked_miss = tile
                mp.commandv("script-message", "jellyfin-trickplay-need", tostring(seconds))
            end
        end
        return
    end
    pending_thumb = nil
    if allow_request and (absolute < safe_first or absolute > safe_last) and not asked_edge then
        asked_edge = true
        mp.commandv("script-message", "jellyfin-trickplay-need", tostring(seconds))
    end
    if frame ~= last_frame or x ~= last_x or y ~= last_y then
        mp.commandv("overlay-add", overlay_id, x, y, path,
            frame * width * height * 4, "bgra", width, height, width * 4)
        shown, last_frame, last_x, last_y = true, frame, x, y
    end
end

local function handle(event)
    local args = event.args
    if args[1] == "jellyfin-trickplay-clear" then
        clear()
        count, interval, width, height = 0, 0, 0, 0
        path, first, total = "", 0, 0
        safe_first, safe_last, frames_per_tile = 0, 0, 1
        asked_edge, asked_miss = false, nil
        publish_info()
    elseif args[1] == "jellyfin-trickplay-info" then
        clear()
        interval = tonumber(args[2]) or 0
        width = tonumber(args[3]) or 0
        height = tonumber(args[4]) or 0
        total = tonumber(args[5]) or 0
        frames_per_tile = math.max(1, tonumber(args[6]) or 1)
        count, path, first = 0, "", 0
        safe_first, safe_last = 0, 0
        asked_edge, asked_miss = false, nil
        publish_info()
    elseif args[1] == "jellyfin-trickplay-window" then
        count = tonumber(args[2]) or 0
        interval = tonumber(args[3]) or 0
        width = tonumber(args[4]) or 0
        height = tonumber(args[5]) or 0
        path = args[6] or ""
        first = tonumber(args[7]) or 0
        total = tonumber(args[8]) or count
        safe_first = tonumber(args[9]) or first
        safe_last = tonumber(args[10]) or (first + count - 1)
        asked_edge, asked_miss, last_frame = false, nil, -1
        publish_info()
        mp.commandv("script-message", "jellyfin-trickplay-ready", path)
        if pending_thumb then
            render_thumb(pending_thumb.seconds, pending_thumb.x, pending_thumb.y, false)
        end
    elseif args[1] == "thumb" then
        local seconds = tonumber(args[2])
        local x, y = tonumber(args[3]), tonumber(args[4])
        render_thumb(seconds, x, y, true)
    elseif args[1] == "clear" then
        clear()
        asked_miss = nil
    end
end

mp.register_event("client-message", handle)
publish_info()
