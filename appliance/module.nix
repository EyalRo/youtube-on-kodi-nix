# NixOS module for the media appliance back end: `mediad` (library daemon) and the
# optional `artsync` artwork job.
{ config, lib, pkgs, ... }:

let
  cfg = config.services.media-appliance;
  inherit (lib) mkEnableOption mkOption mkIf types;
  debugBuild = cfg.package.debug or false;
  # `VLOGS` is read by applog (the shared logging library) to push structured JSON to
  # VictoriaLogs; unset disables the push and leaves the journal as the only sink.
  vlogsEnv = lib.optionalAttrs (cfg.victorialogs != null) { VLOGS = cfg.victorialogs; };
in
{
  options.services.media-appliance = {
    enable = mkEnableOption "the media appliance library daemon (mediad)";

    package = mkOption {
      type = types.package;
      description = "Package providing the mediad and artsync binaries.";
    };

    user = mkOption {
      type = types.str;
      default = "mediad";
      description = "User the services run as. Needs read access to the library.";
    };

    group = mkOption {
      type = types.str;
      default = "mediad";
    };

    mediaRoot = mkOption {
      type = types.path;
      default = "/media";
      description = "Library root: movies/, tv/, youtube/, roms/. The services wait for this mount.";
    };

    stateDir = mkOption {
      type = types.path;
      default = "/persist/mediad";
      description = "Where the catalog database lives. Must be on a persisted path.";
    };

    bind = mkOption {
      type = types.str;
      default = "127.0.0.1:8730";
      description = "Address the HTTP API listens on.";
    };

    rescanSeconds = mkOption {
      type = types.ints.unsigned;
      default = 900;
      description = "How often to rescan the library; 0 only scans on request.";
    };

    victorialogs = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "192.168.0.39:9428";
      description = "VictoriaLogs host:port. When set, mediad and artsync push their logs there as structured JSON (service/host/level/fields queryable).";
    };

    releaseDbDir = mkOption {
      type = types.nullOr types.path;
      default = null;
      description = "Directory of libretro .dat files, used for game release dates.";
    };

    logLevel = mkOption {
      type = types.str;
      default = "info";
      description = "Log filter (error, warn, info, debug, trace; per-target filters allowed). Logs are JSON on the journal.";
    };

    updateCheck = {
      enable = mkEnableOption "the upgrade check: fetches the newest published version number so the UI can badge the settings button";

      url = mkOption {
        type = types.str;
        default = "https://github.com/EyalRo/youtube-on-kodi-nix/releases/latest/download/VERSION";
        description = "A plain-text file holding the newest published appliance version (CI publishes it beside the binaries).";
      };

      file = mkOption {
        type = types.str;
        default = "/var/lib/appliance-update/available-version";
        description = "Where the fetched version is written (world-readable); the UI reads it.";
      };

      schedule = mkOption {
        type = types.str;
        default = if debugBuild then "*:0/5" else "*-*-* 04:30:00";
        defaultText = lib.literalExpression ''if the package is a debug build then "*:0/5" else "*-*-* 04:30:00"'';
        description = "systemd OnCalendar expression. Every 5 minutes on a debug build, daily otherwise.";
      };

      install = {
        flake = mkOption {
          type = types.nullOr types.str;
          default = null;
          example = "git+http://host:3000/me/nixos#nuc14";
          description = ''
            The flake of this machine's own configuration. When set, the settings page offers to install
            a newer version: `appliance-upgrade.service` runs `nixos-rebuild boot` on it (the new
            system boots next time; nothing restarts). Null disables installing from the UI.
          '';
        };

        overrideInputs = mkOption {
          type = types.attrsOf types.str;
          default = { };
          example = {
            appliance-bin = "https://github.com/EyalRo/youtube-on-kodi-nix/releases/download/latest/appliance-x86_64-linux.tar.gz";
            youtube-on-kodi = "github:EyalRo/youtube-on-kodi-nix";
          };
          description = ''
            Flake inputs of `install.flake` to re-fetch (`--override-input name url`) instead of using
            the pinned flake.lock, so the build gets the new release without committing a lock update.
          '';
        };
      };
    };

    artsync = {
      enable = mkEnableOption "the poster artwork fetcher (local cache, never written to the library)";

      tmdbKeyFile = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "/persist/artsync/tmdb.key";
        description = "File holding a TMDB API key (v3) or read token (v4); a string, not a path, so the secret stays out of the Nix store. Without it, sources that need no key are used: iTunes, TVmaze, Wikipedia and Wikidata.";
      };

      schedule = mkOption {
        type = types.str;
        default = "*-*-* 00/6:30:00";
        description = "systemd OnCalendar expression.";
      };

      maxLookups = mkOption {
        type = types.ints.unsigned;
        default = 0;
        description = "Lookups per run; 0 means all.";
      };
    };
  };

  config = mkIf cfg.enable {
    users.users = mkIf (cfg.user == "mediad") {
      mediad = { isSystemUser = true; group = cfg.group; };
    };
    users.groups = mkIf (cfg.group == "mediad") { mediad = { }; };

    systemd.tmpfiles.rules =
      [ "d ${cfg.stateDir} 0750 ${cfg.user} ${cfg.group} -" ]
      ++ [ "d ${cfg.stateDir}/art 0750 ${cfg.user} ${cfg.group} -" ]
      # At boot no install is running, whatever the file says after a power cut in the middle of one,
      # and an old failure is no longer news.
      ++ lib.optional cfg.updateCheck.enable "r! ${dirOf cfg.updateCheck.file}/upgrade-status";

    systemd.services.mediad = {
      description = "Media appliance library daemon";
      wantedBy = [ "multi-user.target" ];
      after = [ "network.target" ];
      unitConfig.RequiresMountsFor = [ cfg.mediaRoot cfg.stateDir ];
      # For "Fix match" and details opened before artsync has found them.
      path = [ pkgs.curl ];
      environment = {
        MEDIAD_MEDIA_ROOT = toString cfg.mediaRoot;
        MEDIAD_DB = "${cfg.stateDir}/mediad.sqlite";
        MEDIAD_BIND = cfg.bind;
        MEDIAD_RESCAN_SECS = toString cfg.rescanSeconds;
        MEDIAD_LOG = cfg.logLevel;
        MEDIAD_ART_CACHE = "${cfg.stateDir}/art";
        SSL_CERT_FILE = "/etc/ssl/certs/ca-bundle.crt";
      } // vlogsEnv
      // lib.optionalAttrs (cfg.artsync.tmdbKeyFile != null) {
        MEDIAD_TMDB_KEY_FILE = cfg.artsync.tmdbKeyFile;
      }
      // lib.optionalAttrs (cfg.releaseDbDir != null) {
        MEDIAD_RELEASE_DB = toString cfg.releaseDbDir;
      };
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/mediad";
        User = cfg.user;
        Group = cfg.group;
        Restart = "on-failure";
        RestartSec = 5;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        NoNewPrivileges = true;
        ReadWritePaths = [ cfg.stateDir ];
        ReadOnlyPaths = [ cfg.mediaRoot ];
      };
    };

    systemd.services.artsync = mkIf cfg.artsync.enable {
      description = "Fetch missing poster artwork into the local cache";
      after = [ "mediad.service" "network-online.target" ];
      wants = [ "network-online.target" ];
      requires = [ "mediad.service" ];
      path = [ pkgs.curl ];
      environment = {
        ARTSYNC_MEDIAD = cfg.bind;
        ARTSYNC_CACHE = "${cfg.stateDir}/art";
        ARTSYNC_MAX_LOOKUPS = toString cfg.artsync.maxLookups;
        ARTSYNC_LOG = cfg.logLevel;
        SSL_CERT_FILE = "/etc/ssl/certs/ca-bundle.crt";
      } // vlogsEnv
      // lib.optionalAttrs (cfg.artsync.tmdbKeyFile != null) {
        ARTSYNC_TMDB_KEY_FILE = cfg.artsync.tmdbKeyFile;
      };
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${cfg.package}/bin/artsync";
        User = cfg.user;
        Group = cfg.group;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        NoNewPrivileges = true;
        ReadWritePaths = [ "${cfg.stateDir}/art" ];
        TimeoutStartSec = "2h";
      };
    };

    systemd.timers.artsync = mkIf cfg.artsync.enable {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnBootSec = "2min";
        OnCalendar = cfg.artsync.schedule;
        Persistent = true;
      };
    };

    # Only learns the version number; installing is a separate, verified step. A bad or missing reply
    # leaves the previous file alone, and anything that is not a dotted version is discarded.
    systemd.services.appliance-update-check = mkIf cfg.updateCheck.enable {
      description = "Look up the newest published appliance version";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      path = [ pkgs.curl pkgs.coreutils pkgs.gnugrep ];
      environment.SSL_CERT_FILE = "/etc/ssl/certs/ca-bundle.crt";
      script = ''
        out=${cfg.updateCheck.file}
        v=$(curl -fsSL --max-time 30 --max-filesize 64 ${lib.escapeShellArg cfg.updateCheck.url} | head -n1 | tr -d ' \r')
        printf '%s\n' "$v" | grep -Eq '^v?[0-9]+(\.[0-9]+){1,3}$' || { echo "unexpected reply: $v" >&2; exit 1; }
        printf '%s\n' "$v" > "$out.tmp"
        chmod 0644 "$out.tmp"
        mv "$out.tmp" "$out"
      '';
      serviceConfig = {
        Type = "oneshot";
        User = cfg.user;
        Group = cfg.group;
        StateDirectory = "appliance-update";
        StateDirectoryMode = "0755";
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        NoNewPrivileges = true;
        TimeoutStartSec = "2min";
      };
    };

    systemd.timers.appliance-update-check = mkIf cfg.updateCheck.enable {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnBootSec = "5min";
        OnCalendar = cfg.updateCheck.schedule;
        Persistent = true;
        RandomizedDelaySec = if debugBuild then "0" else "30m";
      };
    };

    # Started from the settings page (polkit rule in kiosk.nix). Builds the new system as the next
    # boot entry. `upgrade-status` is running/done/failed and the version, for the UI; `pending` names
    # the version waiting for a reboot (the UI shows it until it is the version that runs). Why an
    # install failed is in this unit's journal.
    systemd.services.appliance-upgrade = mkIf (cfg.updateCheck.enable && cfg.updateCheck.install.flake != null) {
      description = "Install the newest appliance version as the next boot entry";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      path = [ config.nix.package pkgs.nixos-rebuild pkgs.git pkgs.openssh pkgs.coreutils ];
      environment.HOME = "/root";
      script = ''
        dir=${dirOf cfg.updateCheck.file}
        mkdir -p "$dir"
        want=$(head -n1 ${cfg.updateCheck.file} | tr -d ' \r')
        echo "running $want" > "$dir/upgrade-status"
        nixos-rebuild boot --refresh --flake ${lib.escapeShellArg cfg.updateCheck.install.flake} \
          ${lib.concatStringsSep " " (lib.mapAttrsToList (n: u: "--override-input ${lib.escapeShellArg n} ${lib.escapeShellArg u}") cfg.updateCheck.install.overrideInputs)}
        printf '%s\n' "$want" > "$dir/pending"
        echo "done $want" > "$dir/upgrade-status"
      '';
      # Runs however the install ended, a timeout or a kill included, so the settings page never keeps
      # saying "Installing".
      postStop = ''
        status=${dirOf cfg.updateCheck.file}/upgrade-status
        if [ "$SERVICE_RESULT" != success ] && read -r _ want < "$status"; then
          echo "failed $want" > "$status"
        fi
      '';
      serviceConfig = {
        Type = "oneshot";
        TimeoutStartSec = "1h";
      };
    };
  };
}
