# Spike VM test: the UI as a Wayland client under cage, with the player launched as a child
# (UI_HANDOFF=child) and also a Wayland client. Nothing releases the display, so the UI keeps
# its process, focus and page across a playback.
{ pkgs, appliance, ui, module, retroarch ? null, rom ? null }:

pkgs.testers.runNixOSTest {
  name = "media-appliance-cage";

  nodes.machine = { pkgs, ... }: {
    imports = [ module ];
    boot.initrd.kernelModules = [ "virtio_gpu" ];
    virtualisation.memorySize = 3072;
    virtualisation.cores = 10;
    virtualisation.qemu.options = [ "-vga none" "-device virtio-gpu-pci,xres=1920,yres=1080" ];
    hardware.graphics.enable = true;
    systemd.services."getty@tty1".enable = false;
    systemd.services."autovt@".enable = false;
    fonts.packages = [ pkgs.noto-fonts pkgs.dejavu_fonts ];
    environment.systemPackages = [ appliance ui pkgs.cage pkgs.mpv pkgs.coreutils pkgs.ffmpeg pkgs.jq pkgs.sqlite pkgs.procps pkgs.wlr-randr pkgs.alsa-utils ] ++ pkgs.lib.optional (retroarch != null) retroarch;
    boot.kernelModules = [ "snd-dummy" ];
    systemd.tmpfiles.rules = [ "d /media/movies 0755 root root -" "d /media/tv 0755 root root -" ];
    services.media-appliance = { enable = true; package = appliance; rescanSeconds = 0; };
  };

  testScript = ''
    import json
    import os
    API = "http://127.0.0.1:8730"

    def api(path):
        return json.loads(machine.succeed(f"curl -sf {API}{path}"))

    def movie(title, seconds, color):
        d = f"/media/movies/{title} (2024)"
        machine.succeed(f"mkdir -p '{d}'")
        machine.succeed(f"ffmpeg -loglevel error -f lavfi -i testsrc=size=320x180:rate=10 -t {seconds} -c:v libx264 -preset ultrafast '{d}/{title} (2024).mkv'")
        machine.succeed(f"ffmpeg -loglevel error -f lavfi -i color=c={color}:size=400x600 -frames:v 1 '{d}/poster.jpg'")

    def ui_log():
        return machine.succeed("journalctl -u ui.service --no-pager -o cat")

    def start_ui(dim=300):
        machine.succeed(
            "systemd-run --unit=ui --collect"
            " -E HOME=/root -E XDG_RUNTIME_DIR=/run/user-ui -E LIBSEAT_BACKEND=builtin"
            " -E LIBGL_ALWAYS_SOFTWARE=1 -E MESA_LOADER_DRIVER_OVERRIDE=llvmpipe -E WLR_RENDERER=pixman -E WLR_NO_HARDWARE_CURSORS=1"
            " -E SLINT_BACKEND=winit -E SLINT_SCALE_FACTOR=1"
            " -E UI_HANDOFF=child -E UI_PLAY=play -E PLAYER_WAYLAND=1"
            f" -E DIM_AFTER_SECS={dim}"
            " -E PLAYER_MPV_ARGS='--vo=gpu --profile=fast --ao=null --hwdec=no' -E PLAYER_AUDIO_DEVICE=alsa/default"
            ${pkgs.lib.optionalString (retroarch != null) ''" -E PLAYER_RETROARCH=${retroarch}/bin/retroarch -E PLAYER_CORE_DIR=${retroarch}/lib/retroarch/cores"''}
            " -E PATH=/run/current-system/sw/bin"
            " sh -c 'mkdir -p /run/user-ui && chmod 700 /run/user-ui && exec cage -s -- appliance-ui'"
        )

    def shown(name, why):
        # The picture must reach the screen: a black frame compresses to a few hundred bytes.
        # Software GL needs a few seconds for its first frame, so look again for up to 30 s.
        for _ in range(15):
            machine.screenshot(name)
            if os.path.getsize(os.path.join(machine.out_dir, name + ".png")) > 5000:
                return
            machine.sleep(2)
        raise Exception(why)

    machine.wait_for_unit("mediad.service")
    machine.wait_for_file("/dev/dri/card0")
    # Long enough that the player is still in front when we look at it.
    movie("Alpha", 30, "0x3a6ea5")
    movie("Bravo", 30, "0xa53a6e")
    machine.succeed(f"curl -sf -XPOST {API}/rescan")

    with subtest("cage starts and the UI draws as a Wayland client"):
        # A page and focus saved before a reboot must not survive a fresh start in cage mode.
        machine.succeed("mkdir -p /tmp/appliance-ui && echo '2 1' > /tmp/appliance-ui/focus && echo 'c-stale 0 0' > /tmp/appliance-ui/detail")
        start_ui()
        machine.wait_until_succeeds("journalctl -u ui.service --no-pager -o cat | grep -q 'rows loaded'", timeout=90)
        machine.succeed("test ! -e /tmp/appliance-ui/detail && test ! -e /tmp/appliance-ui/focus")
        assert "page opened" not in ui_log(), ui_log()
        machine.sleep(5)
        machine.screenshot("cage-1-ui")
        assert os.path.getsize(os.path.join(machine.out_dir, "cage-1-ui.png")) > 20000
        # The load times are measured to the frame that shows the cards.
        for wait in ["first_screen", "cards_ready", "cards", "pictures"]:
            assert f'"timing":"{wait}"' in ui_log(), ui_log()

    with subtest("keys reach the UI through cage"):
        for k in ["right", "down"]:
            machine.send_key(k)
            machine.sleep(1)

    def sound_state():
        return machine.succeed("cat /proc/asound/card0/pcm0p/sub0/status").strip().splitlines()[0]

    with subtest("the UI keeps the sound device open, so the first tick is not lost"):
        assert sound_state() == "state: RUNNING", sound_state() + ui_log()

    pid_before = machine.succeed("pgrep -f '^/run/current-system/sw/bin/appliance-ui$'").strip()

    with subtest("choosing a movie plays it in front while the UI process lives on"):
        machine.send_key("ret")
        machine.wait_until_succeeds("journalctl -u ui.service --no-pager -o cat | grep -q 'handing the display to play'", timeout=30)
        machine.wait_until_succeeds("pgrep -x play", timeout=30)
        machine.sleep(3)
        shown("cage-2-playing", "playing frame is blank")
        # The UI let go of the sound device (the test player uses none, so nobody has it now).
        assert sound_state() == "closed", sound_state() + ui_log()
        # The 30 s clip must still be playing: the player did not die at start.
        machine.succeed("pgrep -x play")
        assert machine.succeed("pgrep -f '^/run/current-system/sw/bin/appliance-ui$'").strip() == pid_before

    with subtest("Back ends the player and the same UI, page and focus are back"):
        machine.send_key("esc")
        machine.wait_until_succeeds("journalctl -u ui.service --no-pager -o cat | grep -q 'play returned'", timeout=60)
        machine.sleep(3)
        machine.screenshot("cage-3-back")
        assert sound_state() == "state: RUNNING", sound_state() + ui_log()
        assert machine.succeed("pgrep -f '^/run/current-system/sw/bin/appliance-ui$'").strip() == pid_before
        assert "mpv exited" in ui_log(), ui_log()
        assert ui_log().count("rows loaded") == 1, ui_log()

    ${pkgs.lib.optionalString (rom != null) ''
    with subtest("a game (Mega Drive ROM) runs RetroArch as a Wayland client, UI process unchanged"):
        machine.succeed("mkdir -p /media/roms/megadrive && cp ${rom} '/media/roms/megadrive/Test Game.smd'")
        refreshed = int(machine.succeed("journalctl -u ui.service --no-pager -o cat | grep -c 'rows refreshed' || true").strip())
        machine.succeed(f"curl -sf -XPOST {API}/rescan")
        rows = api("/rows")["rows"]
        print("rows:", [r["id"] for r in rows])
        gi = [i for i, r in enumerate(rows) if "game" in r["id"].lower()]
        assert gi, rows
        # The UI polls mediad; it must have loaded the game rows before the down keys can reach them.
        machine.wait_until_succeeds(f"test $(journalctl -u ui.service --no-pager -o cat | grep -c 'rows refreshed' || true) -gt {refreshed}", timeout=60)
        machine.sleep(2)
        # Focus came back on the movies row (row 1) after the last playback; the game groups follow it.
        for _ in range(gi[0] - 1):
            machine.send_key("down")
            machine.sleep(1)
        machine.send_key("ret")  # the Genesis group tile opens the list of its games
        machine.wait_until_succeeds("journalctl -u ui.service --no-pager -o cat | grep -q 'show all opened'", timeout=30)
        machine.sleep(1)
        machine.send_key("ret")  # the only game
        machine.wait_until_succeeds("journalctl -u ui.service --no-pager -o cat | grep -c 'handing the display to play' | grep -q 2", timeout=30)
        machine.wait_until_succeeds("pgrep -f '[g]enesis_plus_gx_libretro'", timeout=60)
        # RetroArch under software GL takes a while to start; wait until the core is running frames.
        machine.wait_until_succeeds("grep -q SET_GEOMETRY /tmp/retroarch-*.log", timeout=120)
        machine.sleep(3)
        shown("cage-4-game", "game frame is blank")
        machine.succeed("pgrep -f '[g]enesis_plus_gx_libretro'")
        # RetroArch asks for a second press before it quits, and under software GL it samples keys only
        # once per slow frame, so hold each press for 300 ms and repeat the pair until it quits.
        for _ in range(4):
            machine.send_monitor_command("sendkey esc 300")
            machine.sleep(1)
            machine.send_monitor_command("sendkey esc 300")
            machine.sleep(8)
            if machine.execute("journalctl -u ui.service --no-pager -o cat | grep -c 'play returned' | grep -q 2")[0] == 0:
                break
        machine.wait_until_succeeds("journalctl -u ui.service --no-pager -o cat | grep -c 'play returned' | grep -q 2", timeout=30)
        machine.sleep(3)
        machine.screenshot("cage-5-back-from-game")
        assert machine.succeed("pgrep -f '^/run/current-system/sw/bin/appliance-ui$'").strip() == pid_before
        assert ui_log().count("rows loaded") == 1, ui_log()
    ''}

    # At boot the UI is up before the NAS is mounted, and mediad starts only after that.
    def chosen_too_early():
        return ui_log().count("a title was chosen before the library was ready")

    with subtest("without the library and without earlier titles, the UI says it is loading"):
        machine.succeed("systemctl stop ui.service mediad.service; rm -rf /tmp/appliance-ui")
        machine.succeed("journalctl --rotate && journalctl --vacuum-time=1s")
        start_ui()
        machine.wait_until_succeeds("journalctl -u ui.service --no-pager -o cat | grep -q '\"timing\":\"first_screen\"'", timeout=90)
        machine.sleep(3)
        machine.screenshot("cage-6-loading-empty")
        assert "rows refreshed from mediad" not in ui_log(), ui_log()

    with subtest("the titles appear by themselves once the library is there"):
        machine.succeed("systemctl start mediad.service")
        machine.wait_until_succeeds("journalctl -u ui.service --no-pager -o cat | grep -q 'rows refreshed from mediad'", timeout=15)
        machine.wait_until_succeeds("journalctl -u ui.service --no-pager -o cat | grep -q '\"timing\":\"pictures\"'", timeout=30)
        machine.sleep(2)
        machine.screenshot("cage-7-loaded")

    with subtest("titles of the last run are shown but not played while the library is away"):
        machine.succeed("systemctl stop ui.service mediad.service")
        machine.succeed("journalctl --rotate && journalctl --vacuum-time=1s")
        start_ui()
        machine.wait_until_succeeds("journalctl -u ui.service --no-pager -o cat | grep -q '\"timing\":\"first_screen\"'", timeout=90)
        assert '"from_cache":true' in ui_log(), ui_log()
        machine.sleep(3)
        machine.screenshot("cage-8-loading-cached")
        machine.send_key("ret")
        machine.sleep(2)
        machine.screenshot("cage-9-not-ready")
        assert chosen_too_early() == 1, ui_log()
        assert "handing the display to play" not in ui_log(), ui_log()
        # Much later it says that something is wrong, and it recovers without a restart.
        machine.wait_until_succeeds("journalctl -u ui.service --no-pager -o cat | grep -q 'is the NAS mounted'", timeout=60)
        machine.sleep(1)
        machine.screenshot("cage-10-unreachable")
        machine.succeed("systemctl start mediad.service")
        machine.wait_until_succeeds("journalctl -u ui.service --no-pager -o cat | grep -q 'rows refreshed from mediad'", timeout=15)
        machine.sleep(1)
        machine.send_key("ret")
        machine.wait_until_succeeds("journalctl -u ui.service --no-pager -o cat | grep -q 'handing the display to play'", timeout=30)

    # How often the UI or the player (whose lines come through mpv's log) has said `text`.
    def said(text, times):
        machine.wait_until_succeeds(f"test $(journalctl -u ui.service --no-pager -o cat | grep -c '{text}') -ge {times}", timeout=60)

    with subtest("a menu and a paused video dim when nobody presses anything, and a press only wakes them"):
        machine.succeed("systemctl stop ui.service")
        machine.succeed("journalctl --rotate && journalctl --vacuum-time=1s")
        start_ui(dim=10)
        said("rows refreshed from mediad", 1)
        said("screen dimmed", 1)
        machine.sleep(1)
        machine.screenshot("cage-11-menu-dimmed")
        machine.send_key("ret")
        said("brought the screen back", 1)
        machine.sleep(2)
        machine.screenshot("cage-12-menu-woken")
        assert "handing the display to play" not in ui_log(), ui_log()
        machine.send_key("ret")
        said("handing the display to play", 1)
        machine.wait_until_succeeds("pgrep -x play", timeout=30)
        shown("cage-13-playing", "playing frame is blank")
        machine.send_key("ret")  # pause
        said("screen dimmed", 2)
        machine.sleep(1)
        machine.screenshot("cage-14-paused-dimmed")
        machine.send_key("ret")
        said("brought the screen back", 2)
        machine.sleep(1)
        machine.screenshot("cage-15-paused-woken")
        machine.succeed("pgrep -x play")
  '';
}
