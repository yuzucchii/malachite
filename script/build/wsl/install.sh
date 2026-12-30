#!/bin/sh
# Puts a version of Malachite into its Linux on Windows. The app runs this as root, in the folder where it unpacked
# malachite-engine.tar; running it again is safe.
#   install.sh <folder with the Claude login of this Windows user, as this Linux sees it, or ""> [<setting of their git>=<value>…]
set -eu
new="$(cd "$(dirname "$0")" && pwd)"
login="${1:-}"
[ $# = 0 ] || shift

chmod 755 "$new"
install -d -m 755 /etc/malachite
{
  echo "MLC_HOME=/data"
  echo "MLC_AGENT_DOCKER=/run/agents-docker/docker.sock"
  echo "PATH=/opt/malachite/current:/home/malachite/.local/bin:/home/malachite/.cargo/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
  # On a drive of Windows every file belongs to somebody else. `mlc vcs sync <project>` turns the sync on (docs/specs/git-sync.md §4).
  printf 'GIT_CONFIG_COUNT=1\nGIT_CONFIG_KEY_0=safe.directory\nGIT_CONFIG_VALUE_0="*"\n'
  printf 'MLC_GIT_CONFIG=/etc/malachite/gitconfig\nMLC_GIT_SYNC=0\n'
  # The login itself is never read here.
  # The sign-in of Grok is in the folder next to it.
  # Quoted so that systemd and a shell read the same: a user of Windows may be called "Ana & Co".
  [ -z "$login" ] || echo "MLC_CLAUDE_ACCOUNT_DIR=\"$(printf %s "$login" | sed 's/[\\"$`]/\\&/g')\""
  [ -z "$login" ] || echo "MLC_GROK_ACCOUNT_DIR=\"$(printf %s "$(dirname "$login")/.grok" | sed 's/[\\"$`]/\\&/g')\""
} > /etc/malachite/env
# The settings of the git on Windows, for what mlcd commits. Agents do not get them.
: > /etc/malachite/gitconfig.new
for s in "$@"; do git config --file /etc/malachite/gitconfig.new "${s%%=*}" "${s#*=}"; done
chmod 644 /etc/malachite/gitconfig.new && mv /etc/malachite/gitconfig.new /etc/malachite/gitconfig
# What this computer needs beyond that; an update leaves it alone.
[ -e /etc/malachite/env.local ] || : > /etc/malachite/env.local
printf 'set -a\n. /etc/malachite/env\n. /etc/malachite/env.local\nset +a\n' > /etc/profile.d/malachite.sh

install -m 644 "$new/wsl.conf" /etc/wsl.conf
install -m 644 "$new/agents-docker.service" /etc/systemd/system/agents-docker.service
install -d -o malachite -g malachite -m 700 /data /data/categories
systemctl daemon-reload
systemctl enable --now agents-docker.service

old="$(readlink /opt/malachite/current || true)"
ln -sfn "$new" /opt/malachite/next && mv -T /opt/malachite/next /opt/malachite/current
/opt/malachite/current/subzero install --system --user malachite --env-file /etc/malachite/env

# The version before this one stays, to go back to; older ones go.
for v in /opt/malachite/v-*; do
  [ "$v" = "$new" ] || [ "$v" = "$old" ] || rm -rf "$v"
done
# Last: the app takes this file as "installed".
echo "${new##*/v-}" > /opt/malachite/VERSION
