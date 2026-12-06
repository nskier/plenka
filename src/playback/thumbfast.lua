local utils = require "mp.utils"

local count, interval, width, height = 0, 0, 0, 0
local path, first, total = "", 0, 0
local microbatch_frames, focus_microbatch = 1, 0
local shown, last_frame, last_x, last_y = false, -1, nil, nil
local asked = nil
local overlay_id = 46

local function publish_info()
    local data = utils.format_json({
        width = width,
        height = height,
        scale_factor = 1,
        disabled = count == 0,
        available = count > 0,
        overlay_id = overlay_id,
    })
    if data then mp.commandv("script-message", "thumbfast-info", data) end
end

local function clear()
    if shown then mp.commandv("overlay-remove", overlay_id) end
    shown, last_frame, last_x, last_y = false, -1, nil, nil
end

local function handle(event)
    local args = event.args
    if args[1] == "jellyfin-trickplay-clear" then
        clear()
        count = 0
        publish_info()
    elseif args[1] == "jellyfin-trickplay-window" then
        count = tonumber(args[2]) or 0
        interval = tonumber(args[3]) or 0
        width = tonumber(args[4]) or 0
        height = tonumber(args[5]) or 0
        path = args[6] or ""
        first = tonumber(args[7]) or 0
        total = tonumber(args[8]) or count
        microbatch_frames = tonumber(args[9]) or math.max(count, 1)
        focus_microbatch = tonumber(args[10]) or 0
        asked, last_frame = nil, -1
        publish_info()
        mp.commandv("script-message", "jellyfin-trickplay-ready", path)
    elseif args[1] == "thumb" then
        local seconds = tonumber(args[2])
        local x, y = tonumber(args[3]), tonumber(args[4])
        if count == 0 or not seconds or not x or not y or interval <= 0 then return end
        local absolute = math.max(0, math.min(math.floor(seconds * 1000 / interval), total - 1))
        local frame = absolute - first
        if frame < 0 or frame >= count then
            local microbatch = math.floor(absolute / microbatch_frames)
            if asked ~= microbatch then
                asked = microbatch
                clear()
                count = 0
                publish_info()
                mp.commandv("script-message", "jellyfin-trickplay-need", tostring(seconds))
            end
            return
        end
        local microbatch = math.floor(absolute / microbatch_frames)
        if microbatch ~= focus_microbatch and asked ~= microbatch then
            asked = microbatch
            mp.commandv("script-message", "jellyfin-trickplay-need", tostring(seconds))
        end
        if frame ~= last_frame or x ~= last_x or y ~= last_y then
            mp.commandv("overlay-add", overlay_id, x, y, path,
                frame * width * height * 4, "bgra", width, height, width * 4)
            shown, last_frame, last_x, last_y = true, frame, x, y
        end
    elseif args[1] == "clear" then
        clear()
    end
end

mp.register_event("client-message", handle)
publish_info()
