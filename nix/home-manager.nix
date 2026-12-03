# Home Manager module: one user systemd daemon (+ socket) per instance.
#
# Token is a file path so consumers can wire sops, agenix, etc.
# Prefer importing via the flake (`homeManagerModules.default`) so `package`
# is defaulted; if you import this file directly, set `package` yourself.
{ config, lib, pkgs, ... }:
let
  cfg = config.services.telegram-bots;

  instanceModule = { name, ... }: {
    options = {
      enable = lib.mkEnableOption "this telegram-bots instance";

      tokenFile = lib.mkOption {
        type = lib.types.path;
        description = ''
          Path to a file containing the Bot API token (one line). Typically a
          sops-nix or agenix secret path.
        '';
      };

      chatIds = lib.mkOption {
        type = lib.types.listOf lib.types.int;
        example = [ 8348310754 ];
        description = ''
          Destination Telegram chat ids for notify/ask. First id is used for
          outbound messages. Required non-empty when enabled.
        '';
      };

      allowedUserIds = lib.mkOption {
        type = lib.types.listOf lib.types.int;
        default = [ ];
        description = ''
          Telegram user ids allowed to answer asks / run commands. Empty allows
          any user in allowed chats.
        '';
      };

      allowedChatIds = lib.mkOption {
        type = lib.types.listOf lib.types.int;
        default = [ ];
        description = ''
          Telegram chat ids allowed for inbound traffic. Empty allows every chat.
          Outbound notify/ask still uses chatIds.
        '';
      };

      guestMode = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Handle BotFather guest mentions (answerGuestQuery).";
      };

      timezone = lib.mkOption {
        type = lib.types.str;
        default = "UTC";
        description = "IANA timezone passed to command scripts as TELEGRAM_BOTS_TIMEZONE.";
      };

      socketPath = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "/run/user/1000/telegram-bots-agent.sock";
        description = ''
          Override the control socket path (`TELEGRAM_BOTS_SOCKET`).
          When null, the daemon uses `$STATE_DIRECTORY/telegram-bots.sock`.
        '';
      };

      extraEnvironment = lib.mkOption {
        type = lib.types.attrsOf lib.types.str;
        default = { };
        example = {
          RUST_LOG = "info";
        };
        description = "Extra environment variables for the daemon unit.";
      };

      context = lib.mkOption {
        type = lib.types.attrs;
        default = { };
        description = ''
          Opaque JSON object exported to command scripts as TELEGRAM_BOTS_CONTEXT
          (payers, calendar ids, …).
        '';
      };

      features.builtinHelp = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Auto-handle /help from command descriptions.";
      };

      defaultCommand = lib.mkOption {
        type = lib.types.nullOr (lib.types.submodule runnableModule);
        default = null;
        description = ''
          Optional runner for free-form messages (no leading /). Same package
          + argv contract as commands; TELEGRAM_BOTS_COMMAND=default.
        '';
      };

      callbackCommand = lib.mkOption {
        type = lib.types.nullOr (lib.types.submodule runnableModule);
        default = null;
        description = ''
          Optional runner for inline buttons posted with `telegram-bots post
          --button Label=data`. Receives TELEGRAM_BOTS_CALLBACK_DATA and
          TELEGRAM_BOTS_CALLBACK_MESSAGE_ID (plus the usual chat/user env).
        '';
      };

      orca = lib.mkOption {
        type = lib.types.nullOr (lib.types.submodule orcaModule);
        default = null;
        description = ''
          Route free-form messages from allowed users in private chats to an
          Orca bot instead of running defaultCommand. Slash commands still run.
          Requires non-empty allowedUserIds; mutually exclusive with
          defaultCommand and callbackCommand.
        '';
      };

      commands = lib.mkOption {
        type = lib.types.attrsOf (lib.types.submodule commandModule);
        default = { };
        description = "Slash commands (key = primary name, no leading /).";
      };
    };
  };

  orcaModule = {
    options = {
      bot = lib.mkOption {
        type = lib.types.str;
        example = "BrownFam";
        description = "Orca bot name that receives handoffs (`--to bot:<name>`).";
      };
      package = lib.mkOption {
        type = lib.types.nullOr lib.types.package;
        default = null;
        description = ''
          Orca CLI package. When null the daemon uses `orca` from PATH
          (or the absolute path in `TELEGRAM_BOTS_ORCA_CLI`).
        '';
      };
      timeoutSec = lib.mkOption {
        type = lib.types.ints.positive;
        default = 30;
        description = "Kill the handoff send after this many seconds.";
      };
      ack = lib.mkOption {
        type = lib.types.enum [
          "none"
          "typing"
        ];
        default = "none";
        description = ''
          Immediate acknowledgement when a message is queued for Orca:
          "typing" sends a Telegram typing indicator (best effort).
        '';
      };
      sendDirs = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        example = [ "/home/me/Sync/imgs" ];
        description = ''
          Extra absolute directories `telegram-bots send-file` may upload from,
          besides the instance's attachments dir. The daemon refuses to start
          if an entry is relative, missing, or equals/contains the state dir,
          token file or settings file.
        '';
      };
    };
  };

  runnableModule = {
    options = {
      package = lib.mkOption {
        type = lib.types.package;
        example = lib.literalExpression ''
          pkgs.writeShellScriptBin "brown-fam-default" '''
            set -euo pipefail
            # free-form "trotty paid 40 lunch" → "$1"=trotty "$2"=paid …
            echo "got: $*"
          '''
        '';
        description = ''
          Executable (typically writeShellScriptBin). Message words are
          appended as argv.
        '';
      };
      timeoutSec = lib.mkOption {
        type = lib.types.ints.positive;
        default = 60;
        description = "Kill the process group after this many seconds.";
      };
      env = lib.mkOption {
        type = lib.types.attrsOf lib.types.str;
        default = { };
        description = "Extra environment for this runner only.";
      };
    };
  };

  commandModule = {
    options = {
      description = lib.mkOption {
        type = lib.types.str;
        default = "";
        description = "setMyCommands / help text.";
      };
      aliases = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Alternate slash names (e.g. calendar for cal).";
      };
      package = lib.mkOption {
        type = lib.types.package;
        example = lib.literalExpression ''
          pkgs.writeShellScriptBin "brown-fam-expense" '''
            set -euo pipefail
            # argv from "/expense 15 coffee" → "$1"=15 "$2"=coffee
            echo "logged: $*"
          '''
        '';
        description = ''
          Executable for this slash command (typically writeShellScriptBin).
          Message args after /name are appended as argv.
        '';
      };
      timeoutSec = lib.mkOption {
        type = lib.types.ints.positive;
        default = 60;
        description = "Kill the process group after this many seconds.";
      };
      env = lib.mkOption {
        type = lib.types.attrsOf lib.types.str;
        default = { };
        description = "Extra environment for this command only.";
      };
    };
  };

  runnableSettings = cmd: {
    inherit (cmd) env;
    command = lib.getExe cmd.package;
    timeoutSec = cmd.timeoutSec;
  };

  settingsFor = name: inst: pkgs.writeText "telegram-bots-${name}-settings.json" (builtins.toJSON {
    instance = name;
    chatIds = inst.chatIds;
    allowedUserIds = inst.allowedUserIds;
    allowedChatIds = inst.allowedChatIds;
    guestMode = inst.guestMode;
    timezone = inst.timezone;
    context = inst.context;
    features.builtinHelp = inst.features.builtinHelp;
    defaultCommand =
      if inst.defaultCommand != null then runnableSettings inst.defaultCommand else null;
    callbackCommand =
      if inst.callbackCommand != null then runnableSettings inst.callbackCommand else null;
    orca =
      if inst.orca != null then {
        bot = inst.orca.bot;
        timeoutSec = inst.orca.timeoutSec;
        ack = inst.orca.ack;
        sendDirs = inst.orca.sendDirs;
        cli = if inst.orca.package != null then lib.getExe inst.orca.package else null;
      } else null;
    commands = lib.mapAttrs (_: cmd: {
      inherit (cmd) description aliases;
    } // runnableSettings cmd) inst.commands;
  });

  enabledInstances = lib.filterAttrs (_: inst: inst.enable) cfg.instances;
in
{
  options.services.telegram-bots = {
    package = lib.mkOption {
      type = lib.types.package;
      description = "telegram-bots package.";
    };

    instances = lib.mkOption {
      type = lib.types.attrsOf (lib.types.submodule instanceModule);
      default = { };
      description = ''
        Telegram bot instances. Attr key is the instance id used with
        `telegram-bots --instance <name> notify|ask|ping`.
      '';
    };
  };

  config = lib.mkIf (enabledInstances != { }) {
    assertions = lib.concatLists (lib.mapAttrsToList (name: inst: [
      {
        assertion = inst.chatIds != [ ];
        message = "services.telegram-bots.instances.${name}.chatIds must be non-empty.";
      }
      {
        assertion = inst.orca == null || inst.allowedUserIds != [ ];
        message = "services.telegram-bots.instances.${name}.orca requires non-empty allowedUserIds.";
      }
      {
        assertion = inst.orca == null || (inst.defaultCommand == null && inst.callbackCommand == null);
        message = "services.telegram-bots.instances.${name}.orca is mutually exclusive with defaultCommand and callbackCommand.";
      }
    ]) enabledInstances);

    home.packages = [ cfg.package ];

    systemd.user.services = lib.mapAttrs' (name: inst:
      lib.nameValuePair "telegram-bots-${name}" {
        Unit = {
          Description = "telegram-bots instance ${name}";
          After = [ "network-online.target" ];
          Wants = [ "network-online.target" ];
        };
        Service = {
          ExecStart = "${lib.getExe cfg.package} --instance ${lib.escapeShellArg name} daemon";
          Restart = "on-failure";
          RestartSec = 5;
          StateDirectory = "telegram-bots-${name}";
          Environment = [
            "TELEGRAM_BOTS_INSTANCE=${name}"
            "TELEGRAM_BOTS_TOKEN_FILE=${inst.tokenFile}"
            "TELEGRAM_BOTS_SETTINGS=${settingsFor name inst}"
          ]
          ++ lib.optionals (inst.socketPath != null) [
            "TELEGRAM_BOTS_SOCKET=${inst.socketPath}"
          ]
          ++ lib.mapAttrsToList (k: v: "${k}=${v}") inst.extraEnvironment;

          NoNewPrivileges = true;
          PrivateTmp = true;
          RestrictSUIDSGID = true;
          LockPersonality = true;
          # Off: command runners (e.g. cursor-agent / Node V8) need W^X.
          MemoryDenyWriteExecute = false;
          RestrictRealtime = true;
          SystemCallArchitectures = "native";
        };
        Install.WantedBy = [ "default.target" ];
      }
    ) enabledInstances;
  };
}
