-- Runs pausemenu.lua (arg 1) against a stand-in for mpv's `mp` module and checks what the remote and
-- the clock do while the next episode waits. Started by a test in src/lib.rs.

local messages, timers, commands, properties, osd

local mp = {}
function mp.get_time() return 0 end
function mp.get_property() return nil end
function mp.get_property_number() return nil end
function mp.get_property_native(name) return properties[name] end
function mp.set_property(name, v) properties[name] = v end
mp.set_property_number = mp.set_property
mp.set_property_native = mp.set_property
function mp.commandv(...) commands[#commands + 1] = table.concat({ ... }, " ") end
function mp.set_osd_ass(_, _, s) osd = s end
function mp.observe_property() end
function mp.register_script_message(name, f) messages[name] = f end
local function timer(period, f)
    local t = { period = period, f = f, alive = true }
    function t:kill() self.alive = false end
    timers[#timers + 1] = t
    return t
end
mp.add_timeout = timer
mp.add_periodic_timer = timer
package.loaded["mp"] = mp
package.loaded["mp.msg"] = { info = function() end }

local function fresh()
    messages, timers, commands, properties, osd = {}, {}, {}, {}, ""
    dofile(arg[1])
    messages["up-next"]("S1 E2", "Second", "/tv/two.mkv", "0")
end
local function seconds(n)
    for _ = 1, n do
        for _, t in ipairs(timers) do
            if t.alive then t.f() end
        end
    end
end
local function key(name) messages.key(name) end
local function ran() return table.concat(commands, "; ") end
local function expect(got, want, what)
    assert(got == want, string.format("%s: got '%s', want '%s'", what, tostring(got), tostring(want)))
end

local LOAD = "loadfile /tv/two.mkv replace"

fresh()
assert(osd:find("Up next") and osd:find("S1 E2") and osd:find("Second") and osd:find("Plays in 10 s"), osd)
seconds(9)
expect(ran(), "", "before the time is up")
assert(osd:find("Plays in 1 s"), osd)
seconds(1)
expect(ran(), LOAD, "after ten seconds")
expect(osd, "", "the panel is gone")
expect(properties["force-media-title"], "Second", "title")
expect(properties.start, "none", "start")
seconds(30)
expect(ran(), LOAD, "it is loaded once")

fresh()
seconds(3)
key("ok")
expect(ran(), LOAD, "OK plays at once")

fresh()
key("back")
expect(ran(), "quit", "Back stops")
seconds(30)
expect(ran(), "quit", "and nothing plays after it")

fresh()
key("down")
expect(ran(), "", "moving does nothing yet")
key("ok")
expect(ran(), "quit", "OK on Stop stops")

fresh()
key("down")
key("up")
key("ok")
expect(ran(), LOAD, "back on Play now")

fresh()
key("stop")
expect(ran(), "quit", "Stop stops")

-- An episode left half-way resumes there.
fresh()
messages["up-next"]("S1 E3", "Third", "/tv/three.mkv", "312.5")
seconds(10)
expect(ran(), "loadfile /tv/three.mkv replace", "the newest offer counts")
expect(properties.start, "312.5", "resume")
