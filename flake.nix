{
  description = "Shmetflix: a self-hosted living-room media appliance (library, YouTube, retro games) for NixOS";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-25.11";
  # Raspberry Pi 5 kernel, firmware, bootloader and FFmpeg. Keeps its own nixpkgs, which its binary
  # cache is built from.
  inputs.nixos-raspberrypi.url = "github:nvmd/nixos-raspberrypi/main";

  outputs = { self, nixpkgs, nixos-raspberrypi }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in
    {
      packages = forAll (pkgs: {
        # The appliance runs debug builds for now: the debug logs are compiled in and the default
        # log filter is debug. `appliance-release` and `appliance-ui-release` leave them out.
        default = pkgs.callPackage ./appliance/package.nix { debug = true; };
        appliance = pkgs.callPackage ./appliance/package.nix { debug = true; };
        appliance-ui = pkgs.callPackage ./appliance/ui/package.nix { debug = true; };
        appliance-release = pkgs.callPackage ./appliance/package.nix { };
        appliance-ui-release = pkgs.callPackage ./appliance/ui/package.nix { };
      });

      # The appliance binaries CI compiled (the `latest` release), instead of building from source:
      #   (youtube-on-kodi.lib.prebuilt pkgs inputs.appliance-bin).appliance / .appliance-ui
      lib.prebuilt = pkgs: src: pkgs.callPackage ./appliance/prebuilt.nix { } src;

      # Media appliance back end (mediad). Set `services.media-appliance.package`
      # to `youtube-on-kodi.packages.<system>.appliance`.
      nixosModules.appliance = import ./appliance/module.nix;

      # The UI on the main display (tty1, its own user and logind session), for real hardware;
      # set `services.media-appliance.kiosk.package` to `packages.<system>.appliance-ui`.
      nixosModules.appliance-kiosk = import ./appliance/kiosk.nix;

      # Hands-on QA VM (the NAS library from the workstation's /mnt/media): see appliance/qa-vm.nix
      nixosConfigurations.appliance-qa = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          ({ pkgs, ... }: import ./appliance/qa-vm.nix {
            inherit pkgs;
            appliance = pkgs.callPackage ./appliance/package.nix { };
            ui = pkgs.callPackage ./appliance/ui/package.nix { };
            module = ./appliance/module.nix;
            nfsShare = "192.168.0.100:/volume1/k8s/media-media-library-pvc-be51baa2-d7e2-4676-9de6-9961383f11bb";
          })
          "${nixpkgs}/nixos/modules/virtualisation/qemu-vm.nix"
        ];
      };

      # Raspberry Pi 5, as a micro-SD card image: see appliance/rpi5.nix
      nixosConfigurations.rpi5 = nixos-raspberrypi.lib.nixosSystem {
        modules = [ ./appliance/rpi5.nix ];
      };

      # VM test: nix build .#checks.x86_64-linux.appliance -L
      checks.x86_64-linux.appliance-ui =
        let pkgs = nixpkgs.legacyPackages.x86_64-linux;
        in import ./appliance/test-ui.nix {
          inherit pkgs;
          appliance = pkgs.callPackage ./appliance/package.nix { };
          ui = pkgs.callPackage ./appliance/ui/package.nix { };
          module = ./appliance/module.nix;
        };

      # Spike: UI and player as Wayland clients under cage (no display handoff).
      checks.x86_64-linux.appliance-cage =
        let pkgs = nixpkgs.legacyPackages.x86_64-linux;
        in import ./appliance/test-cage.nix {
          inherit pkgs;
          appliance = pkgs.callPackage ./appliance/package.nix { };
          ui = pkgs.callPackage ./appliance/ui/package.nix { };
          module = ./appliance/module.nix;
          retroarch =
            let unfree = import nixpkgs { system = "x86_64-linux"; config.allowUnfree = true; };
            in unfree.retroarch.withCores (c: [ c.genesis-plus-gx ]);
          # Set CAGE_TEST_ROM=<path to a small Mega Drive ROM> and build with --impure to include the game subtest.
          rom = let p = builtins.getEnv "CAGE_TEST_ROM";
                in if p == "" then null else builtins.path { path = /. + p; name = "test-rom.smd"; };
        };

      # The Controllers page against a fake BlueZ.
      checks.x86_64-linux.appliance-bluetooth =
        let pkgs = nixpkgs.legacyPackages.x86_64-linux;
        in import ./appliance/test-bluetooth.nix {
          inherit pkgs;
          appliance = pkgs.callPackage ./appliance/package.nix { };
          ui = pkgs.callPackage ./appliance/ui/package.nix { };
          module = ./appliance/module.nix;
        };

      checks.x86_64-linux.appliance-handoff =
        let pkgs = nixpkgs.legacyPackages.x86_64-linux;
        in import ./appliance/test-handoff.nix {
          inherit pkgs;
          appliance = pkgs.callPackage ./appliance/package.nix { };
          module = ./appliance/module.nix;
        };

      checks.x86_64-linux.appliance-player =
        let pkgs = nixpkgs.legacyPackages.x86_64-linux;
        in import ./appliance/test-player.nix {
          inherit pkgs;
          appliance = pkgs.callPackage ./appliance/package.nix { };
          module = ./appliance/module.nix;
        };

      checks.x86_64-linux.appliance =
        let pkgs = nixpkgs.legacyPackages.x86_64-linux;
        in import ./appliance/test.nix {
          inherit pkgs;
          appliance = pkgs.callPackage ./appliance/package.nix { };
          module = ./appliance/module.nix;
        };
    };
}
