-- Runs pausemenu.lua (arg 1) against a stand-in for mpv's `mp` module and checks when a paused video
-- is dimmed and what wakes it. Started by a test in src/lib.rs.

local messages, timers, commands, properties, observers, osd, now

local mp = {}
function mp.get_time() return now end
function mp.get_property() return nil end
function mp.get_property_number() return nil end
function mp.get_property_native(name) return properties[name] end
function mp.set_property(name, v)
    properties[name] = v
    if observers[name] then observers[name](name, v) end
end
mp.set_property_number = mp.set_property
mp.set_property_native = mp.set_property
function mp.commandv(...) commands[#commands + 1] = table.concat({ ... }, " ") end
function mp.set_osd_ass(_, _, s) osd = s end
function mp.observe_property(name, _, f) observers[name] = f end
function mp.register_script_message(name, f) messages[name] = f end
local function timer(period, f, once)
    local t = { period = period, f = f, due = now + period, once = once, alive = true }
    function t:kill() self.alive = false end
    timers[#timers + 1] = t
    return t
end
function mp.add_timeout(period, f) return timer(period, f, true) end
function mp.add_periodic_timer(period, f) return timer(period, f, false) end
package.loaded["mp"] = mp
package.loaded["mp.msg"] = { info = function() end }

local setting
function os.getenv(name) return name == "DIM_AFTER_SECS" and setting or nil end

local function fresh(after)
    setting = after
    messages, timers, commands, properties, observers, osd, now = {}, {}, {}, { pause = false }, {}, "", 0
    dofile(arg[1])
    observers.pause("pause", false)
end
local function seconds(n)
    for _ = 1, n do
        now = now + 1
        for _, t in ipairs(timers) do
            if t.alive and now >= t.due then
                t.due = now + t.period
                t.alive = not t.once
                t.f()
            end
        end
    end
end
local function key(name) messages.key(name) end
local function pause() mp.set_property("pause", true) end
-- Black over the whole screen, and not the lighter one behind a panel.
local function dimmed() return osd:find("&H000000&\\1a&H40&\\p1}m 0 0 l 1280 0 1280 720 0 720", 1, true) ~= nil end
local function expect(got, want, what)
    assert(got == want, string.format("%s: got '%s', want '%s'", what, tostring(got), tostring(want)))
end

-- Playing never dims; neither does seeking keep a count.
fresh()
seconds(4000)
key("right")
seconds(4000)
expect(dimmed(), false, "a playing video")

fresh()
pause()
seconds(299)
expect(dimmed(), false, "before five minutes")
seconds(1)
expect(dimmed(), true, "after five minutes")
assert(osd:find("PAUSED"), "the overlay is still there, under it")

-- The press that wakes it does nothing else, whichever it is; the next one does.
for _, name in ipairs({ "ok", "back", "playpause", "left", "down", "other" }) do
    fresh()
    pause()
    seconds(300)
    key(name)
    expect(dimmed(), false, name .. " wakes")
    expect(properties.pause, true, name .. " only wakes")
    expect(#commands, 0, name .. " only wakes")
    key("ok")
    expect(properties.pause, true, "the same press from another device")
end
now = now + 0.5
key("ok")
expect(properties.pause, false, "the next press plays on")
seconds(4000)
expect(dimmed(), false, "playing again")

fresh()
pause()
seconds(300)
key("stop")
expect(commands[1], "quit", "Stop stops, dimmed or not")

-- Every press while it is paused starts the count over, and it dims again after a wake.
fresh()
pause()
seconds(200)
key("right")
seconds(299)
expect(dimmed(), false, "counted from the last press")
seconds(1)
expect(dimmed(), true, "and then it dims")
key("ok")
seconds(300)
expect(dimmed(), true, "again")
mp.set_property("pause", false)
expect(dimmed(), false, "resumed from elsewhere")

-- The settings and "Stop playing?" over a paused video dim as well.
fresh()
pause()
key("down")
key("ok")
assert(osd:find("Subtitle delay"), osd)
seconds(300)
expect(dimmed(), true, "the settings")
key("back")
assert(osd:find("Subtitle delay"), "still in the settings")
now = now + 1
key("back")
assert(not osd:find("Subtitle delay"), "the next press leaves them")

fresh()
key("back")
assert(osd:find("Stop playing?", 1, true), osd)
seconds(300)
expect(dimmed(), true, "Stop playing?")
key("down")
now = now + 1
key("ok")
expect(commands[1], nil, "the wake did not move to Stop playback")

-- The countdown to the next episode is never dimmed.
fresh()
pause()
seconds(298)
messages["up-next"]("S1 E2", "Second", "/tv/two.mkv", "0")
seconds(9)
expect(dimmed(), false, "the countdown")

fresh("20")
pause()
seconds(20)
expect(dimmed(), true, "a shorter time")

fresh("0")
pause()
seconds(86400)
expect(dimmed(), false, "switched off")
