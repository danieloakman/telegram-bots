{
  description = "Nix-configured Telegram bots (notify / ask / optional commands)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
    }:
    let
      overlay = final: _prev: {
        telegram-bots = final.callPackage ./nix/package.nix { };
      };
    in
    (flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ overlay ];
        };
        package = pkgs.telegram-bots;
        telegram-msg-skill = pkgs.runCommand "telegram-msg-skill" { } ''
          ${package}/bin/telegram-bots skill > $out
        '';
        ask-dan-skill = pkgs.runCommand "ask-dan-skill" { } ''
          ${package}/bin/telegram-bots skill ask-dan > $out
        '';
      in
      {
        packages.default = package;
        packages.telegram-msg-skill = telegram-msg-skill;
        packages.ask-dan-skill = ask-dan-skill;

        apps.default = {
          type = "app";
          program = "${package}/bin/telegram-bots";
        };

        checks.package = package;
        checks.telegram-msg-skill = telegram-msg-skill;
        checks.ask-dan-skill = ask-dan-skill;

        formatter = pkgs.nixfmt;

        devShells.default = pkgs.mkShell {
          name = "telegram-bots";
          packages = with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
            rust-analyzer
            just
          ];
          RUST_SRC_PATH = "${pkgs.rust.packages.stable.rustPlatform.rustLibSrc}";
        };
      }
    ))
    // {
      overlays.default = overlay;

      homeManagerModules.default =
        { lib, pkgs, ... }:
        {
          imports = [ ./nix/home-manager.nix ];
          config.services.telegram-bots.package =
            lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        };
    };
}
