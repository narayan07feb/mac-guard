//! "Fix network": after low memory the VPN client can keep its tunnel up while its
//! DNS proxy (127.0.2.2) stops answering, so every lookup fails until a reboot. This reconnects
//! VPN step by step without a reboot and never changes a VPN setting.

const SCRIPT: &str = r#"
ok() { [ -n "$(/usr/bin/dig +time=3 +tries=1 +short github.com A 2>/dev/null | grep -E '^[0-9.]+$')" ]; }
wait_ok() { i=0; while [ $i -lt 10 ]; do ok && return 0; sleep 2; i=$((i+1)); done; return 1; }
W=/usr/local/bin/vpn-cli
if ok; then echo "DNS works, nothing to fix"; exit 0; fi
echo "step 1: wake the VPN app and flush the DNS cache"
for p in $(pgrep -f 'VPN.app/Contents'); do kill -CONT "$p" 2>/dev/null; done
dscacheutil -flushcache
wait_ok && { echo "fixed at step 1"; exit 0; }
echo "step 2: VPN disconnect, then connect"
$W disconnect; sleep 2; $W connect
wait_ok && { echo "fixed at step 2"; exit 0; }
echo "step 3: restart the VPN app, then connect"
pkill -x 'VPN'; sleep 2; open -a 'VPN'; sleep 5; $W connect
wait_ok && { echo "fixed at step 3"; exit 0; }
echo "step 4 needs your password: the VPN service itself is stuck"
printf %s 'sudo launchctl kickstart -k system/vpn.daemon' | pbcopy
exit 1
"#;

/// Runs the steps (seconds to a minute) and reports the result as a notice.
pub fn fix() {
    let out = std::process::Command::new("/bin/sh")
        .args(["-c", SCRIPT])
        .output();
    let (ok, text) = match out {
        Ok(o) => (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).trim().to_string(),
        ),
        Err(e) => (false, format!("fix network did not start: {e}")),
    };
    for l in text.lines() {
        crate::guard::log(&format!("fix network: {l}"));
    }
    crate::guard::notify(if ok {
        text.lines().last().unwrap_or("DNS works")
    } else {
        "Network still down. A Terminal command is on the clipboard: paste it and type your password."
    });
}
