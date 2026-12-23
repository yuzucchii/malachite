# Written by Malachite for its terminal, every time one starts: changes here are lost. Yours go in ~/.bashrc.

# What a login shell of Git Bash reads.
[ -f /etc/profile ] && . /etc/profile
for __mlc_f in ~/.bash_profile ~/.bash_login ~/.profile ~/.bashrc; do
  [ -f "$__mlc_f" ] && { . "$__mlc_f"; break; }
done
unset __mlc_f

# Git Bash wraps some programs for windows that are no terminals. This one is.
for __mlc_a in "${!BASH_ALIASES[@]}"; do
  case "${BASH_ALIASES[$__mlc_a]}" in winpty*) unalias "$__mlc_a" ;; esac
done
unset __mlc_a

shopt -s histappend checkwinsize

# The branch of the folder, read from the files of git: starting git for every prompt is slow on Windows.
__mlc_branch() {
  local dir=$PWD line
  __mlc_ref=
  while [ -n "$dir" ]; do
    if [ -f "$dir/.git" ]; then
      read -r line < "$dir/.git" 2>/dev/null
      line=${line#gitdir: }
      case "$line" in /* | ?:*) ;; *) line=$dir/$line ;; esac
      read -r line < "$line/HEAD" 2>/dev/null
    elif [ -f "$dir/.git/HEAD" ]; then
      read -r line < "$dir/.git/HEAD" 2>/dev/null
    else
      # The last one is empty, or a drive.
      case "$dir" in */*) dir=${dir%/*} ;; *) return ;; esac
      continue
    fi
    case "$line" in
      "ref: refs/heads/"*) __mlc_ref=" ${line#ref: refs/heads/}" ;;
      *) __mlc_ref=" ${line:0:7}" ;;
    esac
    return
  done
}

# Where the shell is and whether it waits for a command: Malachite reads both from the title.
__mlc_prompt() {
  history -a
  __mlc_branch
  printf '\e]0;malachite:cwd:%s\a' "$PWD"
}
PROMPT_COMMAND="__mlc_prompt${PROMPT_COMMAND:+; $PROMPT_COMMAND}"
PS0='\e]0;malachite:run\a'"$PS0"

# A short prompt, unless there is one of your own.
case "$PS1" in
  *TITLEPREFIX* | '\s-\v\$ ' | '')
    PROMPT_DIRTRIM=3
    PS1='\[\e[34m\]\w\[\e[90m\]${__mlc_ref}\[\e[0m\] \$ '
    ;;
esac
