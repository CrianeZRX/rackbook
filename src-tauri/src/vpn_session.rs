use serde::Serialize;

use crate::store::shq;

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AutoStatus {
    pub port: Option<u16>,
    pub connected: bool,
    pub error: Option<String>,
}

pub(crate) const SCRIPT: &str = include_str!("vpn_session.py");
const INSTALL: &str = r#"set -eu
umask 077
dir="$HOME/.config/rackbook/vpn-session"
test ! -L "$dir"
mkdir -p "$dir"
case "$(cd "$dir" && pwd -P)" in
  "$(cd "$HOME" && pwd -P)"/*) ;;
  *) echo '代理会话目录必须位于当前账户的主目录内' >&2; exit 1 ;;
esac
chmod 700 "$dir"
tmp=$(mktemp "$dir/.script.XXXXXXXX")
trap 'rm -f "$tmp"' EXIT
cat >"$tmp"
mv -fT "$tmp" "$dir/session.py"
exec python3 "$dir/session.py" "$1"
"#;

pub(crate) fn install_command(action: &str) -> String {
    format!("sh -c {} rackbook {}", shq(INSTALL), shq(action))
}

pub(crate) fn command(action: &str) -> String {
    format!("python3 \"$HOME/.config/rackbook/vpn-session/session.py\" {action}")
}

pub(crate) fn ordinary_shell() -> String {
    format!("sh -c {}", shq(r#"export RACKBOOK_VPN_BYPASS=1
exec "${SHELL:-/bin/sh}" -l"#))
}
