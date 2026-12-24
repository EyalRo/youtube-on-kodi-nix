# The living-room front end on real hardware: the UI (Slint on DRM/KMS) on tty1 under its own
# user and logind session, the way a Kodi box runs Kodi. Pairs with `nixosModules.appliance`
# (mediad, artsync), which it expects on the same machine.
{ config, lib, pkgs, ... }:

let
  cfg = config.services.media-appliance.kiosk;
  backend = config.services.media-appliance;
  inherit (lib) mkEnableOption mkOption mkIf types;
  # Units the UI user may start without a password (see the polkit rule below).
  polkitUnits =
    lib.optional backend.updateCheck.enable "appliance-update-check.service"
    ++ lib.optional (backend.updateCheck.enable && backend.updateCheck.install.flake != null) "appliance-upgrade.service";

  # logind actions behind `systemctl reboot` and `systemctl poweroff`.
  powerActions = [
    "org.freedesktop.login1.reboot"
    "org.freedesktop.login1.reboot-multiple-sessions"
    "org.freedesktop.login1.power-off"
    "org.freedesktop.login1.power-off-multiple-sessions"
  ];

  # The Plymouth theme: the logo centred on the UI's background colour, pulsing gently while the
  # machine starts: from full opacity to 60% and back every 3 seconds, so it is never far from the
  # still logo, whenever the UI takes over. To leave the CPU to the boot, only the logo is redrawn,
  # without its empty margin and at 25 frames a second (Plymouth's default is 50).
  shmetflixTheme = pkgs.runCommand "plymouth-theme-shmetflix" { nativeBuildInputs = [ pkgs.imagemagick ]; } ''
    d=$out/share/plymouth/themes/shmetflix
    mkdir -p $d
    logo=${cfg.package}/share/appliance-ui/logo.png
    magick $logo -trim $d/logo.png
    read -r width height < <(magick identify -format '%w %h\n' $logo)
    read -r left top < <(magick identify -format '%X %Y\n' $d/logo.png) # the margin cut off
    cat > $d/shmetflix.plymouth <<EOF
    [Plymouth Theme]
    Name=Shmetflix
    Description=The Shmetflix logo pulsing on the UI background
    ModuleName=script

    [script]
    ImageDir=$d
    ScriptFile=$d/shmetflix.script
    EOF
    cat > $d/shmetflix.script <<EOF
    Window.SetBackgroundTopColor(0.055, 0.075, 0.094);
    Window.SetBackgroundBottomColor(0.055, 0.075, 0.094);
    logo = Image("logo.png");
    sprite = Sprite(logo);
    sprite.SetX(Window.GetWidth() / 2 - $width / 2 + ''${left#+});
    sprite.SetY(Window.GetHeight() / 2 - $height / 2 + ''${top#+});

    frame = 0;
    fun pulse() {
      sprite.SetOpacity(0.8 + 0.2 * Math.Cos(frame * 2 * Math.Pi / 75));
      frame++;
    }
    if (Plymouth.GetMode() == "boot") {
      Plymouth.SetRefreshRate(25);
      Plymouth.SetRefreshFunction(pulse);
    }
    EOF
  '';

  # No pointer on the TV. cage draws one as soon as any device counts as a mouse (many remotes do) and
  # has no option to leave it out, so it gets a cursor theme whose only cursor is one transparent
  # pixel. Clicks still arrive. The file is a 1x1 Xcursor image with the pixel 0x00000000.
  hiddenCursor = pkgs.runCommand "hidden-cursor-theme" { } ''
    d=$out/share/icons/default/cursors
    mkdir -p $d
    echo 'WGN1chAAAAAAAAEAAQAAAAIA/f8YAAAAHAAAACQAAAACAP3/GAAAAAEAAAABAAAAAQAAAAAAAAAAAAAAAAAAAAAAAAA=' | base64 -d > $d/left_ptr
    ln -s left_ptr $d/default
  '';
  # Set in a wrapper, not in the unit's environment: the PAM session replaces XCURSOR_PATH there.
  cageWithoutCursor = pkgs.writeShellScriptBin "cage" ''
    export XCURSOR_PATH=${hiddenCursor}/share/icons
    exec ${pkgs.cage}/bin/cage "$@"
  '';

  # cage mode: set the wanted output mode (if any) before the UI draws its first frame.
  cageSession = pkgs.writeShellScript "appliance-cage-session" ''
    ${lib.optionalString (cfg.outputMode != null) ''
      # The compositor may not have set up the output yet when this starts ("unknown output"); a
      # 4K TV left on its preferred 30 Hz mode makes every 60 fps game run at half speed. Retry for
      # up to ten seconds.
      for ((n = 0; n < 50; n++)); do
        ${pkgs.wlr-randr}/bin/wlr-randr --output ${cfg.drmConnector} --mode ${cfg.outputMode} && break
        sleep 0.2
      done
    ''}
    exec ${cfg.package}/bin/appliance-ui
  '';

  # Environment shared by both display modes: where mediad is, the player's devices and programs.
  uiEnv = {
    # Absolute: the PAM login session resets PATH, so the unit's `path` never reaches the script.
    UI_PLAY = "${backend.package}/bin/play";
    UI_MEDIAD = backend.bind;
    UI_UPDATE_FILE = backend.updateCheck.file;
    UI_CAN_INSTALL = if backend.updateCheck.enable && backend.updateCheck.install.flake != null then "1" else "";
    PLAYER_MEDIAD = backend.bind;
    PLAYER_AUDIO_DEVICE = cfg.audioDevice;
    PLAYER_RETROARCH = "${cfg.retroarch}/bin/retroarch";
    PLAYER_CORE_DIR = "${cfg.retroarch}/lib/retroarch/cores";
    # The pad profiles: without them RetroArch sees a controller but maps none of its buttons.
    PLAYER_AUTOCONFIG_DIR = "${pkgs.retroarch-joypad-autoconfig}/share/libretro/autoconfig";
    # General MIDI sounds for DOS games' music (DOSBox Pure plays MIDI through a SoundFont).
    PLAYER_SOUNDFONT = "${pkgs.soundfont-generaluser}/share/soundfonts/GeneralUser-GS.sf2";
  } // lib.optionalAttrs (cfg.mpvExtraArgs != "") {
    PLAYER_MPV_ARGS = cfg.mpvExtraArgs;
  } // lib.optionalAttrs (cfg.victorialogs != null) {
    # Shared logging library reads VLOGS; covers the UI's own logs and, through the session,
    # the `play` player it launches.
    VLOGS = cfg.victorialogs;
  };
in
{
  options.services.media-appliance.kiosk = {
    enable = mkEnableOption "the appliance UI on the main display";

    package = mkOption {
      type = types.package;
      description = "Package providing appliance-ui and appliance-ui-session.";
    };

    user = mkOption {
      type = types.str;
      default = "appliance";
      description = "User the UI and the player run as; it gets the display, sound and input devices.";
    };

    drmConnector = mkOption {
      type = types.str;
      default = "HDMI-A-1";
      description = "DRM connector of the TV, for mpv.";
    };

    audioDevice = mkOption {
      type = types.str;
      default = "alsa/hdmi:CARD=PCH,DEV=0";
      description = "mpv audio device (`mpv --audio-device=help`).";
    };

    bootSplash = mkOption {
      type = types.bool;
      default = true;
      description = "Quiet the console and show the Shmetflix logo (Plymouth) from the bootloader until the UI draws.";
    };

    display = mkOption {
      type = types.enum [ "drm" "cage" ];
      default = "drm";
      description = ''
        How the UI owns the display. "drm": the UI takes the DRM master on tty1, exits to hand the
        display to the player and restarts (a black gap on every playback). "cage": a kiosk
        compositor owns the display for the whole session and the UI, mpv and RetroArch are
        Wayland clients, so starting and leaving a video or game never releases the display.
      '';
    };

    outputMode = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "3840x2160@60";
      description = ''
        cage mode only: the output mode to set before the UI starts (`wlr-randr --mode`). Without it
        cage keeps the TV's preferred mode, which is often a 30 Hz one on 4K TVs. The output is `drmConnector`.
      '';
    };

    scaleFactor = mkOption {
      type = types.str;
      default = "2";
      description = "Slint scale factor: 2 for a 4K display, 1 for 1080p.";
    };

    mpvExtraArgs = mkOption {
      type = types.str;
      default = "";
      description = "Extra mpv arguments, appended after the player's defaults.";
    };

    # RetroArch with the libretro cores: NES, SNES, Genesis/SMS/Game Gear,
    # GB/GBC/GBA, and N64 (mupen64plus-next). snes9x and genesis-plus-gx are
    # `unfreeRedistributable`, so the host config must allow unfree
    # (nixpkgs.config.allowUnfree). Override with any
    # `pkgs.retroarch.withCores`-style package.
    retroarch = mkOption {
      type = types.package;
      default = pkgs.retroarch.withCores (cores: [
        cores.nestopia
        cores.snes9x
        cores.genesis-plus-gx
        cores.mgba
        cores.mupen64plus
        cores.fbneo
        cores.dosbox-pure
        cores.picodrive
      ]);
      description = "RetroArch package (with libretro cores) used for game playback.";
    };

    victorialogs = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "192.168.0.39:9428";
      description = "VictoriaLogs host:port. Power events are sent there, and the whole journal is uploaded.";
    };
  };

  config = mkIf cfg.enable {
    users.users.${cfg.user} = {
      isNormalUser = true;
      description = "Appliance UI";
      hashedPassword = "!";
      extraGroups = [ "audio" "input" "render" "video" ];
    };

    # Nothing but the logo on the screen from the bootloader to the first UI frame: no kernel or
    # systemd text on tty1, a Plymouth splash in the same colours as the UI (and as `fbsplash`, which
    # keeps the screen covered between the UI and the player).
    boot = mkIf cfg.bootSplash {
      kernelParams = [ "quiet" "loglevel=3" "udev.log_level=3" "systemd.show_status=false" "vt.global_cursor_default=0" ];
      consoleLogLevel = 0;
      initrd.verbose = false;
      plymouth = {
        enable = true;
        theme = "shmetflix";
        themePackages = [ shmetflixTheme ];
      };
    };

    # tty1 belongs to the UI, not to a login prompt.
    systemd.services."getty@tty1".enable = false;

    fonts.packages = [ pkgs.noto-fonts pkgs.dejavu_fonts ];
    environment.systemPackages = [ cfg.package cfg.retroarch pkgs.mpv pkgs.alsa-utils ];

    # drm mode: the PAM "login" session gives the user logind access to the DRM and input devices.
    systemd.services.appliance-ui = mkIf (cfg.display == "drm") {
      description = "Appliance UI (DRM/KMS)";
      wantedBy = [ "multi-user.target" ];
      # Not after mediad: it waits for the NAS, and the UI shows the last run's titles meanwhile.
      after = [ "systemd-user-sessions.service" "sound.target" ] ++ lib.optional cfg.bootSplash "plymouth-start.service";
      wants = [ "mediad.service" ];
      conflicts = [ "getty@tty1.service" ];
      path = [ backend.package cfg.package cfg.retroarch pkgs.mpv pkgs.alsa-utils ];
      environment = uiEnv // {
        SLINT_BACKEND = "linuxkms-software";
        SLINT_SCALE_FACTOR = cfg.scaleFactor;
        UI_HANDOFF = "exit";
        PLAYER_DRM_CONNECTOR = cfg.drmConnector;
      };
      serviceConfig = {
        # Plymouth lets go of the display (keeping its last frame up) just before the UI takes it.
        ExecStartPre = mkIf cfg.bootSplash "-+${pkgs.plymouth}/bin/plymouth quit --retain-splash";
        User = cfg.user;
        PAMName = "login";
        TTYPath = "/dev/tty1";
        TTYReset = true;
        TTYVHangup = true;
        TTYVTDisallocate = true;
        StandardInput = "tty";
        # StandardInput=tty would make output default to the tty too, where the UI's and the
        # player's logs are lost; the journal is where they are read (and shipped from).
        StandardOutput = "journal";
        StandardError = "journal";
        ExecStart = "${cfg.package}/bin/appliance-ui-session";
        Restart = "always";
        RestartSec = 2;
      };
    };

    # cage mode: the compositor owns the display for the whole session; the UI is its only client
    # at start, and launches mpv / RetroArch as further fullscreen Wayland clients (UI_HANDOFF=child),
    # so nothing ever releases the display. nixpkgs' services.cage runs it on tty1 under the user's
    # logind session.
    services.cage = mkIf (cfg.display == "cage") {
      enable = true;
      package = cageWithoutCursor;
      user = cfg.user;
      program = "${cageSession}";
      environment = uiEnv // {
        SLINT_BACKEND = "winit";
        SLINT_SCALE_FACTOR = cfg.scaleFactor;
        UI_HANDOFF = "child";
        PLAYER_WAYLAND = "1";
        # Back, Home and Menu during a game open a menu with an exit entry (a second window of the UI).
        PLAYER_GAME_MENU = "${cfg.package}/bin/appliance-ui --game-menu";
      };
    };
    systemd.services."cage-tty1" = mkIf (cfg.display == "cage") {
      # Not after mediad: it waits for the NAS, and so for the network. The UI does not need it to
      # start: it shows the titles of the last run and says that the library is loading.
      after = [ "sound.target" ];
      wants = [ "mediad.service" ];
      path = [ backend.package cfg.package cfg.retroarch pkgs.mpv pkgs.alsa-utils ];
      serviceConfig = {
        # Plymouth lets go of the display just before the compositor takes it.
        ExecStartPre = mkIf cfg.bootSplash "-+${pkgs.plymouth}/bin/plymouth quit --retain-splash";
        StandardOutput = "journal";
        StandardError = "journal";
        Restart = "always";
        RestartSec = 2;
      };
    };

    # The UI runs as an unprivileged user, so polkit refuses what it asks for unless told otherwise:
    # the settings page starts the version check and the upgrade (only the start verb, only on those
    # units), and the top bar's reboot and shutdown go through logind. The login1 actions are
    # allowed explicitly because the default policy asks for a password as soon as any other
    # session (an SSH login, say) is open, which a TV has no way to answer.
    security.polkit = {
      enable = true;
      extraConfig = ''
        polkit.addRule(function(action, subject) {
          if (subject.user != "${cfg.user}") return polkit.Result.NOT_HANDLED;
          if (action.id == "org.freedesktop.systemd1.manage-units"
              && ${builtins.toJSON polkitUnits}.indexOf(action.lookup("unit")) >= 0
              && action.lookup("verb") == "start") {
            return polkit.Result.YES;
          }
          if (${builtins.toJSON powerActions}.indexOf(action.id) >= 0) {
            return polkit.Result.YES;
          }
        });
      '';
    };

    services.journald.upload = mkIf (cfg.victorialogs != null) {
      enable = true;
      settings.Upload.URL = "http://${cfg.victorialogs}/insert/journald";
    };
  };
}
