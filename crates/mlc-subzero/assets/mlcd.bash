#!/usr/bin/env bash
# mlc: description="Malachite daemon (agents, chat, VCS, index)" restart=always mem=4G
#
# Started by sub-zero when enabled (daemons/enabled/mlcd). Edit freely: this
# file is the whole definition of how mlcd runs. sub-zero exports MLC_HOME,
# MLC_BIN_DIR, MLC_SZ_RUN and the MLC_SZ tag before running it.
set -euo pipefail
exec "$MLC_BIN_DIR/mlcd" --socket "$MLC_HOME/mlcd.sock"
