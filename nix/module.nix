# Home Manager module: `services.freetube-homesync.enable = true;`
#
# Installs `ftsync` and `freetube-homesync` and runs the tray app for the
# session. Connect once from its menu or with `ftsync login <server>`.
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.freetube-homesync;
in
{
  options.services.freetube-homesync = {
    enable = lib.mkEnableOption "freetube-homesync, FreeTube data synced through a self-hosted server";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "freetube-homesync.packages.\${system}.default";
      description = "The freetube-homesync client package.";
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [ cfg.package ];

    # Tied to the graphical session: tokens live in its Secret Service (KWallet,
    # GNOME Keyring).
    systemd.user.services.freetube-homesync = {
      Unit = {
        Description = "FreeTube sync";
        PartOf = [ "graphical-session.target" ];
        After = [ "graphical-session.target" ];
      };
      Service = {
        ExecStart = lib.getExe' cfg.package "freetube-homesync";
        # Session start and updates belong to this module and the flake.
        Environment = [ "FTSYNC_AUTOSTART_MANAGED=1" ];
        Restart = "on-failure";
        RestartSec = 30;
      };
      Install.WantedBy = [ "graphical-session.target" ];
    };
  };
}
