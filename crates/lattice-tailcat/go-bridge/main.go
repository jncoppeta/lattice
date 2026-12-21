// Native Tailcat WireGuard/DERP engine statically linked into the Lattice CLI binary.
// Powered by Tailscale's open-source github.com/tailscale/tailcat data plane (no Tailscale
// account or control plane required, zero external runtime binaries).
package main

/*
#include <stdlib.h>
#include <stdint.h>
*/
import "C"

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
	"unsafe"

	"github.com/tailscale/tailcat"
	"tailscale.com/types/key"
	"tailscale.com/types/logger"
	"tailscale.com/wgengine/filter"
)

func hasZeroPrefix(b []byte, n int) bool {
	if len(b) < n {
		return false
	}
	for i := 0; i < n; i++ {
		if b[i] != 0 {
			return false
		}
	}
	return true
}

func isBlockedDerpIPAddr(ip net.IP) bool {
	if ip == nil {
		return true
	}
	if v4 := ip.To4(); v4 != nil {
		// Block 0.0.0.0/8 ("this network", routes to loopback on Linux),
		// CGNAT 100.64.0.0/10 (incl. Alibaba IMDS 100.100.100.200),
		// IETF protocol assignments 192.0.0.0/24, benchmarking 198.18.0.0/15,
		// reserved/broadcast 240.0.0.0/4, plus loopback, RFC1918, link-local,
		// unspecified, and multicast.
		if v4[0] == 0 {
			return true
		}
		if v4[0] == 100 && (v4[1]&0xc0) == 64 {
			return true
		}
		if v4[0] == 192 && v4[1] == 0 && v4[2] == 0 {
			return true
		}
		if v4[0] == 198 && (v4[1]&0xfe) == 18 {
			return true
		}
		if v4[0] >= 240 {
			return true
		}
		return v4.IsLoopback() || v4.IsPrivate() || v4.IsLinkLocalUnicast() || v4.IsLinkLocalMulticast() || v4.IsUnspecified() || v4.IsMulticast()
	}
	v16 := ip.To16()
	if v16 == nil {
		return true
	}
	// Block IPv4-compatible IPv6 (::/96, includes :: and ::1)
	if hasZeroPrefix(v16, 12) {
		return true
	}
	// Block NAT64 Well-Known Prefix (64:ff9b::/96, RFC 6052) and Local-Use NAT64 (64:ff9b:1::/48, RFC 8215)
	if v16[0] == 0x00 && v16[1] == 0x64 && v16[2] == 0xff && v16[3] == 0x9b {
		if hasZeroPrefix(v16[4:], 8) || (v16[4] == 0x00 && v16[5] == 0x01) {
			return true
		}
	}
	// Block SIIT IPv4-translated addresses (::ffff:0:0:0/96, RFC 2765)
	if hasZeroPrefix(v16, 8) && v16[8] == 0xff && v16[9] == 0xff && v16[10] == 0x00 && v16[11] == 0x00 {
		return true
	}
	// Block 6to4 (2002::/16, RFC 3056) and Teredo (2001::/32, RFC 4380)
	if v16[0] == 0x20 && v16[1] == 0x02 {
		return true
	}
	if v16[0] == 0x20 && v16[1] == 0x01 && v16[2] == 0x00 && v16[3] == 0x00 {
		return true
	}
	// Block deprecated IPv6 site-local (fec0::/10, RFC 3879)
	if v16[0] == 0xfe && (v16[1]&0xc0) == 0xc0 {
		return true
	}
	// Block discard-only prefix (100::/64, RFC 6666)
	if v16[0] == 0x01 && v16[1] == 0x00 && hasZeroPrefix(v16[2:], 6) {
		return true
	}
	// Block AWS IPv6 IMDS fd00:ec2::/32
	if v16[0] == 0xfd && v16[1] == 0x00 && v16[2] == 0x0e && v16[3] == 0xc2 {
		return true
	}
	return v16.IsLoopback() || v16.IsPrivate() || v16.IsLinkLocalUnicast() || v16.IsLinkLocalMulticast() || v16.IsUnspecified() || v16.IsMulticast()
}

func isBlockedDerpHostname(h string) bool {
	return h == "localhost" ||
		strings.HasSuffix(h, ".localhost") ||
		strings.HasSuffix(h, ".local") ||
		h == "metadata.google.internal" ||
		strings.Contains(h, "%")
}

func isBlockedDerpIP(ipStr string) bool {
	s := strings.TrimSpace(ipStr)
	s = strings.TrimPrefix(s, "[")
	s = strings.TrimSuffix(s, "]")
	if s == "" {
		return false
	}
	// Reject IPv6 zone IDs (%eth0, %25eth0, etc.) before parsing IPs since net.ParseIP returns nil for zoned literals.
	if strings.Contains(s, "%") {
		return true
	}
	ip := net.ParseIP(s)
	if ip == nil {
		return false
	}
	return isBlockedDerpIPAddr(ip)
}

func validateExplicitDerpIPField(raw string, wantV4 bool) error {
	s := strings.TrimSpace(raw)
	s = strings.TrimPrefix(s, "[")
	s = strings.TrimSuffix(s, "]")
	if s == "" || strings.EqualFold(s, "none") {
		return nil
	}
	if strings.Contains(s, "%") {
		return fmt.Errorf("tailcat address rejected: embedded DERP IP contains zone ID")
	}
	ip := net.ParseIP(s)
	if ip == nil {
		return fmt.Errorf("tailcat address rejected: invalid embedded DERP IP %q", raw)
	}
	if wantV4 && ip.To4() == nil {
		return fmt.Errorf("tailcat address rejected: invalid embedded DERP IPv4 %q", raw)
	}
	if !wantV4 && ip.To4() != nil {
		return fmt.Errorf("tailcat address rejected: invalid embedded DERP IPv6 %q", raw)
	}
	if isBlockedDerpIPAddr(ip) {
		return fmt.Errorf("tailcat address rejected: embedded DERP node targets private/loopback/link-local address")
	}
	return nil
}

// resolveAndValidateDerpHost resolves a DERP hostname, rejecting any IPv6 zone IDs
// or mixed public+private DNS responses (every returned IP must be globally routable).
func resolveAndValidateDerpHost(ctx context.Context, host string) ([]net.IP, error) {
	if strings.Contains(host, "%") || isBlockedDerpHostname(host) {
		return nil, fmt.Errorf("DERP host %q is blocked", host)
	}
	ips, err := net.DefaultResolver.LookupIPAddr(ctx, host)
	if err != nil || len(ips) == 0 {
		return nil, fmt.Errorf("DERP host %q failed DNS validation", host)
	}
	validated := make([]net.IP, 0, len(ips))
	for _, ipAddr := range ips {
		if ipAddr.Zone != "" || isBlockedDerpIPAddr(ipAddr.IP) {
			return nil, fmt.Errorf("DERP host %q resolved to blocked address", host)
		}
		validated = append(validated, ipAddr.IP)
	}
	return validated, nil
}

// safeDerpDialContext validates every destination host/IP and pins the validated IP
// directly onto the TCP dial so DNS rebinding cannot bypass DERP SSRF checks.
func safeDerpDialContext(base *net.Dialer) func(ctx context.Context, network, addr string) (net.Conn, error) {
	return func(ctx context.Context, network, addr string) (net.Conn, error) {
		if os.Getenv("LATTICE_TC_ALLOW_INSECURE_TESTS") == "1" {
			return base.DialContext(ctx, network, addr)
		}
		host, port, err := net.SplitHostPort(addr)
		if err != nil {
			return nil, fmt.Errorf("DERP dial rejected: invalid address %q: %w", addr, err)
		}
		cleanHost := strings.ToLower(strings.TrimSuffix(strings.TrimSpace(host), "."))
		if cleanHost == "" || strings.Contains(cleanHost, "%") || isBlockedDerpHostname(cleanHost) {
			return nil, fmt.Errorf("DERP dial rejected: blocked host %q", host)
		}
		if ip := net.ParseIP(cleanHost); ip != nil {
			if isBlockedDerpIPAddr(ip) {
				return nil, fmt.Errorf("DERP dial rejected: blocked IP %q", host)
			}
			return base.DialContext(ctx, network, net.JoinHostPort(ip.String(), port))
		}
		validatedIPs, err := resolveAndValidateDerpHost(ctx, cleanHost)
		if err != nil {
			return nil, fmt.Errorf("DERP dial rejected: %w", err)
		}
		var lastErr error
		for _, ip := range validatedIPs {
			conn, derr := base.DialContext(ctx, network, net.JoinHostPort(ip.String(), port))
			if derr == nil {
				return conn, nil
			}
			lastErr = derr
		}
		if lastErr == nil {
			lastErr = fmt.Errorf("no dialable validated IPs for %q", host)
		}
		return nil, lastErr
	}
}

// validateDialAddr verifies that an untrusted tc... address has a valid
// preshared key, does not attempt to disable DERP TLS verification via
// InsecureForTests (MITM protection), and does not point custom DERP nodes
// at internal/loopback/link-local/metadata IPs (SSRF protection, including DNS
// pinning directly onto embedded DERP node IPs to prevent DNS rebinding TOCTOU).
func validateDialAddr(addr string) (tailcat.Addr, error) {
	ci, err := tailcat.ParseAddr(tailcat.Addr(addr))
	if err != nil {
		return "", err
	}
	if ci.ServerDiscoPublic.IsZero() {
		return "", fmt.Errorf("tailcat address missing disco public key")
	}
	if ci.PresharedKey.IsZero() && os.Getenv("LATTICE_TC_ALLOW_NO_PSK") != "1" {
		return "", fmt.Errorf("tailcat address missing WireGuard preshared key")
	}
	pinnedAny := false
	if os.Getenv("LATTICE_TC_ALLOW_INSECURE_TESTS") != "1" {
		for _, reg := range ci.Region {
			if reg == nil {
				continue
			}
			for _, node := range reg.Nodes {
				if node == nil {
					continue
				}
				if node.InsecureForTests {
					return "", fmt.Errorf("tailcat address rejected: embedded DERP node disables TLS verification")
				}
				if err := validateExplicitDerpIPField(node.IPv4, true); err != nil {
					return "", err
				}
				if err := validateExplicitDerpIPField(node.IPv6, false); err != nil {
					return "", err
				}
				if isBlockedDerpIP(node.STUNTestIP) {
					return "", fmt.Errorf("tailcat address rejected: embedded DERP node STUNTestIP targets blocked address")
				}
				h := strings.ToLower(strings.TrimSuffix(strings.TrimSuffix(strings.TrimPrefix(strings.TrimSpace(node.HostName), "["), "]"), "."))
				if isBlockedDerpHostname(h) || isBlockedDerpIP(h) {
					return "", fmt.Errorf("tailcat address rejected: embedded DERP node targets private/loopback/link-local address")
				}
				if h != "" && net.ParseIP(h) == nil {
					lookupCtx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
					ips, lerr := resolveAndValidateDerpHost(lookupCtx, h)
					cancel()
					if lerr != nil {
						return "", fmt.Errorf("tailcat address rejected: embedded DERP node %q failed validation: %w", h, lerr)
					}
					var pinV4, pinV6 string
					for _, ip := range ips {
						if v4 := ip.To4(); v4 != nil {
							if pinV4 == "" {
								pinV4 = v4.String()
							}
						} else if pinV6 == "" {
							pinV6 = ip.String()
						}
					}
					// Pin validated IP(s) and explicitly disable any unresolved family ("none")
					// so tailcat/derphttp never re-resolves DNS (blocks TOCTOU rebinding).
					if strings.TrimSpace(node.IPv4) == "" {
						if pinV4 != "" {
							node.IPv4 = pinV4
						} else {
							node.IPv4 = "none"
						}
						pinnedAny = true
					}
					if strings.TrimSpace(node.IPv6) == "" {
						if pinV6 != "" {
							node.IPv6 = pinV6
						} else {
							node.IPv6 = "none"
						}
						pinnedAny = true
					}
				}
			}
		}
	}
	if pinnedAny {
		if reencoded := ci.Addr(); reencoded != "" {
			return reencoded, nil
		}
	}
	return tailcat.Addr(addr), nil
}

func main() {}

func init() {
	// Shorten gVisor netstack TCP keepalive from the 2-hour default so silent
	// drops across NAT/Wi-Fi/sleep are detected and cleared in seconds.
	if os.Getenv("TS_NETSTACK_KEEPALIVE_IDLE") == "" {
		_ = os.Setenv("TS_NETSTACK_KEEPALIVE_IDLE", "20s")
	}
	if os.Getenv("TS_NETSTACK_KEEPALIVE_INTERVAL") == "" {
		_ = os.Setenv("TS_NETSTACK_KEEPALIVE_INTERVAL", "5s")
	}
	// Pin validated public IPs on http.DefaultTransport.DialContext so DERP map
	// fetches and HTTP-based DERP dials cannot be bypassed via DNS rebinding.
	if tr, ok := http.DefaultTransport.(*http.Transport); ok {
		cloned := tr.Clone()
		dialer := &net.Dialer{
			Timeout:   30 * time.Second,
			KeepAlive: 30 * time.Second,
		}
		cloned.DialContext = safeDerpDialContext(dialer)
		http.DefaultTransport = cloned
	}
}

// fileDERPMapCache persists Tailcat's fetched DERP map on disk so restarts and
// reconnects skip cold HTTPS DERP fetches and region STUN probes.
type fileDERPMapCache struct {
	mu   sync.Mutex
	path string
}

type derpCacheEntry struct {
	Data     []byte    `json:"data"`
	ETag     string    `json:"etag,omitempty"`
	StoredAt time.Time `json:"stored_at"`
}

func defaultDERPMapCache() tailcat.DERPMapCache {
	base := strings.TrimSpace(os.Getenv("XDG_CACHE_HOME"))
	if base == "" {
		if home, err := os.UserHomeDir(); err == nil && home != "" {
			base = filepath.Join(home, ".cache")
		} else {
			base = filepath.Join(os.TempDir(), fmt.Sprintf("lattice-cache-%d", os.Geteuid()))
		}
	}
	return &fileDERPMapCache{
		path: filepath.Join(base, "lattice", "tailcat", "derpmap-cache.json"),
	}
}

func (c *fileDERPMapCache) loadLocked() map[string]derpCacheEntry {
	out := map[string]derpCacheEntry{}
	raw, err := os.ReadFile(c.path)
	if err != nil {
		return out
	}
	_ = json.Unmarshal(raw, &out)
	return out
}

func (c *fileDERPMapCache) Get(url string) ([]byte, string, time.Time, bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	m := c.loadLocked()
	e, ok := m[url]
	if !ok || len(e.Data) == 0 {
		return nil, "", time.Time{}, false
	}
	return e.Data, e.ETag, e.StoredAt, true
}

func (c *fileDERPMapCache) Put(url string, data []byte, etag string) error {
	c.mu.Lock()
	defer c.mu.Unlock()
	m := c.loadLocked()
	m[url] = derpCacheEntry{
		Data:     append([]byte(nil), data...),
		ETag:     etag,
		StoredAt: time.Now().UTC(),
	}
	if fi, err := os.Lstat(c.path); err == nil && fi.Mode()&os.ModeSymlink != 0 {
		return fmt.Errorf("refusing to overwrite symlinked DERP cache %s", c.path)
	}
	dir := filepath.Dir(c.path)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	raw, err := json.Marshal(m)
	if err != nil {
		return err
	}
	f, err := os.CreateTemp(dir, ".derpmap-cache-*.tmp")
	if err != nil {
		return err
	}
	tmp := f.Name()
	_ = f.Chmod(0o600)
	if _, err := f.Write(raw); err != nil {
		_ = f.Close()
		_ = os.Remove(tmp)
		return err
	}
	if err := f.Close(); err != nil {
		_ = os.Remove(tmp)
		return err
	}
	if err := os.Rename(tmp, c.path); err != nil {
		_ = os.Remove(tmp)
		return err
	}
	return nil
}

var stdoutMu sync.Mutex

func emitJSONLine(v any) {
	b, err := json.Marshal(v)
	if err != nil {
		return
	}
	stdoutMu.Lock()
	fmt.Fprintln(os.Stdout, string(b))
	_ = os.Stdout.Sync()
	stdoutMu.Unlock()
}

func tuneLocalTCP(c net.Conn) {
	tc, ok := c.(*net.TCPConn)
	if !ok {
		return
	}
	_ = tc.SetNoDelay(true)
	_ = tc.SetKeepAlive(true)
	_ = tc.SetKeepAlivePeriod(15 * time.Second)
	_ = tc.SetReadBuffer(1 << 20)
	_ = tc.SetWriteBuffer(1 << 20)
}

// defaultUDPPort is the preferred local UDP port for Tailcat's WireGuard and
// disco traffic: 3478 (STUN/TURN), which outbound firewalls rarely block.
// LATTICE_TAILCAT_UDP_PORT overrides it; 0 means a random port. If the port is
// busy (another Tailcat on this machine), magicsock falls back to a random one.
const defaultUDPPort = 3478

func udpListenPort() uint16 {
	raw := strings.TrimSpace(os.Getenv("LATTICE_TAILCAT_UDP_PORT"))
	if raw == "" {
		return defaultUDPPort
	}
	n, err := strconv.Atoi(raw)
	if err != nil || n < 0 || n > 65535 {
		return defaultUDPPort
	}
	return uint16(n)
}

type persistedKey struct {
	PrivateKey   string `json:"private_key"`
	PublicKey    string `json:"public_key"`
	PresharedKey string `json:"preshared_key"`
}

func setErr(errOut **C.char, err error) C.int32_t {
	if err == nil {
		if errOut != nil {
			*errOut = nil
		}
		return 0
	}
	if errOut != nil {
		*errOut = C.CString(err.Error())
	}
	return 1
}

func setOut(out **C.char, value string) {
	if out != nil {
		*out = C.CString(value)
	}
}

func parseNodePrivateText(raw string) (key.NodePrivate, error) {
	var priv key.NodePrivate
	s := strings.TrimSpace(raw)
	if len(s) == 64 && !strings.Contains(s, ":") {
		s = "privkey:" + s
	}
	if err := priv.UnmarshalText([]byte(s)); err != nil || priv.IsZero() {
		return key.NodePrivate{}, fmt.Errorf("invalid Tailcat private key (expected privkey:<64-hex> or 64-char hex)")
	}
	return priv, nil
}

func parsePresharedKeyText(raw string) (tailcat.PresharedKey, error) {
	var psk tailcat.PresharedKey
	s := strings.TrimSpace(raw)
	if len(s) == 64 && !strings.Contains(s, ":") {
		s = "psk:" + s
	}
	if err := psk.UnmarshalText([]byte(s)); err != nil || psk.IsZero() {
		return tailcat.PresharedKey{}, fmt.Errorf("invalid Tailcat preshared key (expected psk:<64-hex> or 64-char hex)")
	}
	return psk, nil
}

func deriveDeterministicKeys(seed string) (key.NodePrivate, tailcat.PresharedKey, error) {
	privHash := sha256.Sum256([]byte("lattice-tailcat-node-private-v1\x00" + seed))
	defer clear(privHash[:])
	// Standard Curve25519 clamping so the serialized key matches its canonical representation.
	privHash[0] &= 248
	privHash[31] = (privHash[31] & 127) | 64
	priv, err := parseNodePrivateText("privkey:" + hex.EncodeToString(privHash[:]))
	if err != nil {
		return key.NodePrivate{}, tailcat.PresharedKey{}, err
	}
	pskHash := sha256.Sum256([]byte("lattice-tailcat-preshared-key-v1\x00" + seed))
	defer clear(pskHash[:])
	var psk tailcat.PresharedKey
	copy(psk[:], pskHash[:])
	return priv, psk, nil
}

func writePersistedKey(path string, priv key.NodePrivate, psk tailcat.PresharedKey) (persistedKey, error) {
	privTxt, err := priv.MarshalText()
	if err != nil {
		return persistedKey{}, fmt.Errorf("marshal private key: %w", err)
	}
	defer clear(privTxt)
	pskTxt, err := psk.MarshalText()
	if err != nil {
		return persistedKey{}, fmt.Errorf("marshal preshared key: %w", err)
	}
	defer clear(pskTxt)
	pk := persistedKey{
		PrivateKey:   string(privTxt),
		PublicKey:    priv.Public().String(),
		PresharedKey: string(pskTxt),
	}
	if path != "" {
		if fi, lerr := os.Lstat(path); lerr == nil && fi.Mode()&os.ModeSymlink != 0 {
			return persistedKey{}, fmt.Errorf("refusing to overwrite symlinked key file %s", path)
		}
		dir := filepath.Dir(path)
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return persistedKey{}, fmt.Errorf("mkdir key dir: %w", err)
		}
		_ = os.Chmod(dir, 0o700)
		data, err := json.MarshalIndent(pk, "", "  ")
		if err != nil {
			return persistedKey{}, err
		}
		defer clear(data)
		tmpFile, err := os.CreateTemp(dir, ".tailcat-key-*.tmp")
		if err != nil {
			return persistedKey{}, fmt.Errorf("create temp key file: %w", err)
		}
		tmpPath := tmpFile.Name()
		if err := tmpFile.Chmod(0o600); err != nil {
			_ = tmpFile.Close()
			_ = os.Remove(tmpPath)
			return persistedKey{}, err
		}
		if _, err := tmpFile.Write(append(data, '\n')); err != nil {
			_ = tmpFile.Close()
			_ = os.Remove(tmpPath)
			return persistedKey{}, fmt.Errorf("write key file: %w", err)
		}
		_ = tmpFile.Sync()
		_ = tmpFile.Close()
		if err := os.Rename(tmpPath, path); err != nil {
			_ = os.Remove(tmpPath)
			return persistedKey{}, fmt.Errorf("rename key file: %w", err)
		}
		_ = os.Chmod(path, 0o600)
	}
	return pk, nil
}

// resolveKeyWithOverrides resolves the Tailcat keypair without random generation whenever
// explicit key material or a deterministic seed is provided via arguments or environment:
//   - privateKey / LATTICE_TAILCAT_PRIVATE_KEY (+ optional psk / LATTICE_TAILCAT_PSK)
//   - seed / LATTICE_TAILCAT_SEED (deterministic SHA-256 derivation of both keys)
//   - LATTICE_TAILCAT_KEY_FILE (explicit pre-existing JSON key file path)
func resolveKeyWithOverrides(path string, force bool, seed string, privOverride string, pskOverride string) (key.NodePrivate, tailcat.PresharedKey, persistedKey, string, error) {
	if strings.TrimSpace(seed) == "" {
		seed = strings.TrimSpace(os.Getenv("LATTICE_TAILCAT_SEED"))
	}
	if strings.TrimSpace(privOverride) == "" {
		privOverride = strings.TrimSpace(os.Getenv("LATTICE_TAILCAT_PRIVATE_KEY"))
	}
	if strings.TrimSpace(pskOverride) == "" {
		pskOverride = strings.TrimSpace(os.Getenv("LATTICE_TAILCAT_PSK"))
	}
	if path == "" {
		path = strings.TrimSpace(os.Getenv("LATTICE_TAILCAT_KEY_FILE"))
	} else if envFile := strings.TrimSpace(os.Getenv("LATTICE_TAILCAT_KEY_FILE")); envFile != "" && !force {
		// Only override default path when caller didn't pass an explicit non-default override;
		// callers pass explicit path directly when --key-file is used.
		_ = envFile
	}

	if privOverride != "" || pskOverride != "" {
		var priv key.NodePrivate
		var err error
		if privOverride != "" {
			priv, err = parseNodePrivateText(privOverride)
			if err != nil {
				return key.NodePrivate{}, tailcat.PresharedKey{}, persistedKey{}, "", err
			}
		} else if seed != "" {
			priv, _, err = deriveDeterministicKeys(seed)
			if err != nil {
				return key.NodePrivate{}, tailcat.PresharedKey{}, persistedKey{}, "", err
			}
		} else if path != "" {
			// Load existing private key if only --preshared-key was overridden
			existingPriv, _, _, loadErr := loadOrCreateKey(path, false)
			if loadErr != nil {
				return key.NodePrivate{}, tailcat.PresharedKey{}, persistedKey{}, "", loadErr
			}
			priv = existingPriv
		} else {
			return key.NodePrivate{}, tailcat.PresharedKey{}, persistedKey{}, "", fmt.Errorf("--preshared-key requires --private-key, --seed, or an existing key file")
		}

		var psk tailcat.PresharedKey
		if pskOverride != "" {
			psk, err = parsePresharedKeyText(pskOverride)
			if err != nil {
				return key.NodePrivate{}, tailcat.PresharedKey{}, persistedKey{}, "", err
			}
		} else if seed != "" {
			_, psk, err = deriveDeterministicKeys(seed)
			if err != nil {
				return key.NodePrivate{}, tailcat.PresharedKey{}, persistedKey{}, "", err
			}
		} else {
			// Derive PSK deterministically from private key so explicit --private-key is 100% deterministic!
			privTxt, _ := priv.MarshalText()
			defer clear(privTxt)
			pskHash := sha256.Sum256([]byte("lattice-tailcat-derived-psk-v1\x00" + string(privTxt)))
			defer clear(pskHash[:])
			copy(psk[:], pskHash[:])
		}

		pk, err := writePersistedKey(path, priv, psk)
		if err != nil {
			return key.NodePrivate{}, tailcat.PresharedKey{}, persistedKey{}, "", err
		}
		return priv, psk, pk, "explicit", nil
	}

	if seed != "" {
		priv, psk, err := deriveDeterministicKeys(seed)
		if err != nil {
			return key.NodePrivate{}, tailcat.PresharedKey{}, persistedKey{}, "", err
		}
		pk, err := writePersistedKey(path, priv, psk)
		if err != nil {
			return key.NodePrivate{}, tailcat.PresharedKey{}, persistedKey{}, "", err
		}
		return priv, psk, pk, "seed", nil
	}

	priv, psk, pk, err := loadOrCreateKey(path, force)
	if err != nil {
		return key.NodePrivate{}, tailcat.PresharedKey{}, persistedKey{}, "", err
	}
	return priv, psk, pk, "file", nil
}

func loadOrCreateKey(path string, force bool) (key.NodePrivate, tailcat.PresharedKey, persistedKey, error) {
	var zeroPriv key.NodePrivate
	var zeroPSK tailcat.PresharedKey

	if !force && path != "" {
		if fi, lerr := os.Lstat(path); lerr == nil {
			if fi.Mode()&os.ModeSymlink != 0 {
				return zeroPriv, zeroPSK, persistedKey{}, fmt.Errorf("refusing to load symlinked tailcat key file %s", path)
			}
			if fi.Mode().Perm()&0o077 != 0 {
				_ = os.Chmod(path, 0o600)
			}
		}
		if raw, err := os.ReadFile(path); err == nil {
			var pk persistedKey
			if err := json.Unmarshal(raw, &pk); err == nil && pk.PrivateKey != "" {
				if priv, err := parseNodePrivateText(pk.PrivateKey); err == nil && !priv.IsZero() {
					var psk tailcat.PresharedKey
					if pk.PresharedKey != "" {
						parsed, pErr := parsePresharedKeyText(pk.PresharedKey)
						if pErr == nil && !parsed.IsZero() {
							psk = parsed
						} else {
							psk = tailcat.NewPresharedKey()
						}
					} else {
						psk = tailcat.NewPresharedKey()
					}
					pk.PublicKey = priv.Public().String()
					if pskTxt, err := psk.MarshalText(); err == nil {
						pk.PresharedKey = string(pskTxt)
					}
					return priv, psk, pk, nil
				}
			}
		}
	}

	priv := key.NewNode()
	psk := tailcat.NewPresharedKey()
	pk, err := writePersistedKey(path, priv, psk)
	if err != nil {
		return zeroPriv, zeroPSK, persistedKey{}, err
	}
	return priv, psk, pk, nil
}

//export lattice_tc_free
func lattice_tc_free(ptr unsafe.Pointer) {
	if ptr != nil {
		C.free(ptr)
	}
}

//export lattice_tc_version
func lattice_tc_version(out **C.char) C.int32_t {
	setOut(out, "tailcat-native/0.8.0")
	return 0
}

//export lattice_tc_setkey
func lattice_tc_setkey(keyPathC *C.char, seedC *C.char, privKeyC *C.char, pskC *C.char, out **C.char, errOut **C.char) C.int32_t {
	keyPath := ""
	if keyPathC != nil {
		keyPath = strings.TrimSpace(C.GoString(keyPathC))
	}
	seed := ""
	if seedC != nil {
		seed = strings.TrimSpace(C.GoString(seedC))
	}
	privKey := ""
	if privKeyC != nil {
		privKey = strings.TrimSpace(C.GoString(privKeyC))
	}
	psk := ""
	if pskC != nil {
		psk = strings.TrimSpace(C.GoString(pskC))
	}
	_, _, pk, source, err := resolveKeyWithOverrides(keyPath, false, seed, privKey, psk)
	if err != nil {
		return setErr(errOut, err)
	}
	resp := map[string]any{
		"key_path":          keyPath,
		"public_key":        pk.PublicKey,
		"has_preshared_key": pk.PresharedKey != "",
		"source":            source,
	}
	b, err := json.Marshal(resp)
	if err != nil {
		return setErr(errOut, err)
	}
	setOut(out, string(b))
	return setErr(errOut, nil)
}

//export lattice_tc_genkey
func lattice_tc_genkey(keyPathC *C.char, force C.int32_t, out **C.char, errOut **C.char) C.int32_t {
	keyPath := ""
	if keyPathC != nil {
		keyPath = strings.TrimSpace(C.GoString(keyPathC))
	}
	_, _, pk, err := loadOrCreateKey(keyPath, force != 0)
	if err != nil {
		return setErr(errOut, err)
	}
	resp := map[string]any{
		"key_path":          keyPath,
		"public_key":        pk.PublicKey,
		"has_preshared_key": pk.PresharedKey != "",
	}
	b, err := json.Marshal(resp)
	if err != nil {
		return setErr(errOut, err)
	}
	setOut(out, string(b))
	return setErr(errOut, nil)
}

//export lattice_tc_parse
func lattice_tc_parse(addrC *C.char, out **C.char, errOut **C.char) C.int32_t {
	if addrC == nil {
		return setErr(errOut, fmt.Errorf("address is required"))
	}
	addr := strings.TrimSpace(C.GoString(addrC))
	ci, err := tailcat.ParseAddr(tailcat.Addr(addr))
	if err != nil {
		return setErr(errOut, err)
	}
	resp := map[string]any{
		"public_key":        ci.ServerPublic.String(),
		"disco_public_key":  ci.ServerDiscoPublic.String(),
		"has_preshared_key": !ci.PresharedKey.IsZero(),
		"region_id":         ci.RegionID,
	}
	b, err := json.Marshal(resp)
	if err != nil {
		return setErr(errOut, err)
	}
	setOut(out, string(b))
	return setErr(errOut, nil)
}

//export lattice_tc_ping
func lattice_tc_ping(addrC *C.char, untilDirect C.int32_t, timeoutMs C.int64_t, out **C.char, errOut **C.char) C.int32_t {
	if addrC == nil {
		return setErr(errOut, fmt.Errorf("address is required"))
	}
	addr := strings.TrimSpace(C.GoString(addrC))
	safeAddr, err := validateDialAddr(addr)
	if err != nil {
		return setErr(errOut, err)
	}
	if timeoutMs <= 0 {
		timeoutMs = 10000
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Duration(timeoutMs)*time.Millisecond)
	defer cancel()

	cl := &tailcat.Client{
		Server:       safeAddr,
		Logf:         logger.Discard,
		ListenPort:   udpListenPort(),
		DERPMapCache: defaultDERPMapCache(),
	}
	defer cl.Close()

	var last map[string]any
	for {
		pr, err := cl.DiscoPing(ctx)
		if err != nil {
			if last != nil {
				break
			}
			return setErr(errOut, err)
		}
		direct := pr.Endpoint != ""
		last = map[string]any{
			"latency_ms":       float64(int64(pr.LatencySeconds*100000)) / 100.0,
			"latency_seconds":  pr.LatencySeconds,
			"direct":           direct,
			"endpoint":         pr.Endpoint,
			"derp_region_id":   pr.DERPRegionID,
			"derp_region_code": pr.DERPRegionCode,
		}
		if untilDirect == 0 || direct {
			break
		}
		select {
		case <-ctx.Done():
			goto done
		case <-time.After(350 * time.Millisecond):
		}
	}
done:
	b, err := json.Marshal(last)
	if err != nil {
		return setErr(errOut, err)
	}
	setOut(out, string(b))
	return setErr(errOut, nil)
}

func parsePortList(csv string) ([]uint16, error) {
	var ports []uint16
	seen := map[uint16]bool{}
	for _, part := range strings.Split(csv, ",") {
		part = strings.TrimSpace(part)
		if part == "" {
			continue
		}
		n, err := strconv.Atoi(part)
		if err != nil || n < 1 || n > 65535 {
			return nil, fmt.Errorf("invalid port %q", part)
		}
		p := uint16(n)
		if !seen[p] {
			seen[p] = true
			ports = append(ports, p)
		}
	}
	if len(ports) == 0 {
		return nil, fmt.Errorf("at least one port is required")
	}
	return ports, nil
}

//export lattice_tc_serve
func lattice_tc_serve(keyPathC *C.char, regenerate C.int32_t, portsCSVC *C.char, errOut **C.char) C.int32_t {
	keyPath := ""
	if keyPathC != nil {
		keyPath = strings.TrimSpace(C.GoString(keyPathC))
	}
	portsCSV := "3478"
	if portsCSVC != nil && strings.TrimSpace(C.GoString(portsCSVC)) != "" {
		portsCSV = strings.TrimSpace(C.GoString(portsCSVC))
	}
	ports, err := parsePortList(portsCSV)
	if err != nil {
		return setErr(errOut, err)
	}
	priv, psk, _, _, err := resolveKeyWithOverrides(keyPath, regenerate != 0, "", "", "")
	if err != nil {
		return setErr(errOut, err)
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	var servedPorts []filter.PortRange
	for _, p := range ports {
		servedPorts = append(servedPorts, filter.PortRange{First: p, Last: p})
	}
	srv := &tailcat.Server{
		Key:            priv,
		PresharedKey:   psk,
		Logf:           logger.Discard,
		ListenPort:     udpListenPort(),
		DERPMapCache:   defaultDERPMapCache(),
		ServedTCPPorts: servedPorts,
	}
	if err := srv.StartContext(ctx); err != nil {
		return setErr(errOut, fmt.Errorf("tailcat server start: %w", err))
	}
	defer srv.Close()

	var listeners []net.Listener
	var wg sync.WaitGroup
	for _, p := range ports {
		ln, err := srv.Listen(ctx, "tcp", fmt.Sprintf(":%d", p))
		if err != nil {
			for _, old := range listeners {
				_ = old.Close()
			}
			return setErr(errOut, fmt.Errorf("tailcat listen :%d: %w", p, err))
		}
		listeners = append(listeners, ln)
		targetAddr := fmt.Sprintf("127.0.0.1:%d", p)
		connSem := make(chan struct{}, 256)
		wg.Add(1)
		go func(l net.Listener, dest string) {
			defer wg.Done()
			for {
				conn, err := l.Accept()
				if err != nil {
					return
				}
				select {
				case connSem <- struct{}{}:
				default:
					_ = conn.Close()
					continue
				}
				go func(remote net.Conn) {
					defer func() {
						<-connSem
						remote.Close()
					}()
					dialer := net.Dialer{Timeout: 5 * time.Second}
					local, err := dialer.DialContext(ctx, "tcp", dest)
					if err != nil {
						return
					}
					defer local.Close()
					tuneLocalTCP(local)
					tailcat.ProxyConns(remote, local)
				}(conn)
			}
		}(ln, targetAddr)
	}

	// Emit single-line JSON readiness banner (matches Tailcat --json contract)
	listenAddr := string(srv.TailcatAddr())
	emitJSONLine(map[string]any{
		"listenAddr": listenAddr,
		"ports":      ports,
	})

	// Sleep/wake & network-change DERP recovery watchdog:
	// On macOS/Linux laptops that sleep for hours and wake up, half-open TCP
	// sockets to the DERP relay leave the server deaf ("peer offline") even
	// though the process is still alive. Detect wall-clock jumps (>15s over a
	// 5s tick) and SIGUSR1 wake signals, immediately resetting DERP + UDP!
	go func() {
		wakeCh, stopWake := registerWakeSignal()
		defer stopWake()
		ticker := time.NewTicker(5 * time.Second)
		defer ticker.Stop()
		lastWall := time.Now().Round(0)
		for {
			select {
			case <-ctx.Done():
				return
			case <-wakeCh:
				lastWall = time.Now().Round(0)
				srv.ReconnectOnWake()
			case <-ticker.C:
				nowWall := time.Now().Round(0)
				wallDelta := nowWall.Sub(lastWall)
				lastWall = nowWall
				if wallDelta > 15*time.Second || wallDelta < -15*time.Second {
					srv.ReconnectOnWake()
				}
			}
		}
	}()

	<-ctx.Done()
	for _, ln := range listeners {
		_ = ln.Close()
	}
	wg.Wait()
	return setErr(errOut, nil)
}

type fwdMapping struct {
	localAddr  string
	remotePort uint16
}

func parseForwardSpecs(bind, csv string) ([]fwdMapping, error) {
	if bind == "" {
		bind = "127.0.0.1"
	}
	var out []fwdMapping
	for _, raw := range strings.Split(csv, ",") {
		spec := strings.TrimSpace(raw)
		if spec == "" {
			continue
		}
		localPart, remotePart, hasColon := strings.Cut(spec, ":")
		if !hasColon {
			remotePart = localPart
		}
		lp, err := strconv.Atoi(strings.TrimSpace(localPart))
		if err != nil || lp < 0 || lp > 65535 {
			return nil, fmt.Errorf("invalid local port in %q", spec)
		}
		rp, err := strconv.Atoi(strings.TrimSpace(remotePart))
		if err != nil || rp < 1 || rp > 65535 {
			return nil, fmt.Errorf("invalid remote port in %q", spec)
		}
		out = append(out, fwdMapping{
			localAddr:  net.JoinHostPort(bind, strconv.Itoa(lp)),
			remotePort: uint16(rp),
		})
	}
	if len(out) == 0 {
		return nil, fmt.Errorf("at least one local:remote port mapping is required")
	}
	return out, nil
}

//export lattice_tc_forward
func lattice_tc_forward(addrC *C.char, bindC *C.char, specsCSVC *C.char, errOut **C.char) C.int32_t {
	if addrC == nil {
		return setErr(errOut, fmt.Errorf("tailcat address is required"))
	}
	addr := strings.TrimSpace(C.GoString(addrC))
	safeAddr, err := validateDialAddr(addr)
	if err != nil {
		return setErr(errOut, err)
	}
	bind := "127.0.0.1"
	if bindC != nil && strings.TrimSpace(C.GoString(bindC)) != "" {
		bind = strings.TrimSpace(C.GoString(bindC))
	}
	specsCSV := ""
	if specsCSVC != nil {
		specsCSV = strings.TrimSpace(C.GoString(specsCSVC))
	}
	mappings, err := parseForwardSpecs(bind, specsCSV)
	if err != nil {
		return setErr(errOut, err)
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	tcLogf := logger.Discard
	if os.Getenv("LATTICE_TC_DEBUG") == "1" {
		tcLogf = func(format string, args ...any) {
			fmt.Fprintf(os.Stderr, "[tailcat %s] "+format+"\n", append([]any{time.Now().Format("15:04:05.000")}, args...)...)
		}
	}

	derpCache := defaultDERPMapCache()
	endpointProbeCh := make(chan struct{}, 1)
	triggerEndpointProbe := func() {
		select {
		case endpointProbeCh <- struct{}{}:
		default:
		}
	}
	newClient := func() *tailcat.Client {
		return &tailcat.Client{
			Server:             safeAddr,
			Logf:               tcLogf,
			ListenPort:         udpListenPort(),
			DERPMapCache:       derpCache,
			OnEndpointsChanged: triggerEndpointProbe,
		}
	}

	var curClient atomic.Pointer[tailcat.Client]
	var readyOnce atomic.Bool
	curClient.Store(newClient())
	defer func() {
		if c := curClient.Load(); c != nil {
			_ = c.Close()
		}
	}()

	// Singleflight non-destructive recovery:
	// NEVER tear down a live tailcat.Client on a single slow dial or transient
	// proxy error! First probe the live client with Ping(1.8s); if it answers,
	// keep all active WebSockets/terminals alive. Only swap to a fresh client
	// if the live client is genuinely dead (e.g. remote server restarted and
	// forgot our ephemeral WG peer key), and only swap AFTER fresh.Ping succeeds.
	var recoverMu sync.Mutex
	var lastRecover time.Time
	var lastVerifyOK time.Time
	recoverClient := func(pctx context.Context, failedClient *tailcat.Client, fromWakeSignal bool) (*tailcat.Client, bool) {
		recoverMu.Lock()
		defer recoverMu.Unlock()
		cur := curClient.Load()
		if failedClient != nil && cur != failedClient {
			return cur, false
		}
		// If we just verified this client alive within the last 1.5s, don't thrash
		if !fromWakeSignal && time.Since(lastVerifyOK) < 1500*time.Millisecond {
			return cur, false
		}
		// Non-destructive liveness check on the current client first!
		if cur != nil {
			pingTimeout := 1800 * time.Millisecond
			if fromWakeSignal {
				pingTimeout = 2200 * time.Millisecond
			}
			vctx, vcancel := context.WithTimeout(pctx, pingTimeout)
			_, verr := cur.Ping(vctx)
			vcancel()
			if verr == nil {
				lastVerifyOK = time.Now()
				readyOnce.Store(true)
				if fromWakeSignal {
					triggerEndpointProbe()
				}
				return cur, false
			}
		}
		if time.Since(lastRecover) < 2*time.Second {
			return cur, false
		}
		lastRecover = time.Now()
		fresh := newClient()
		warmCtx, cancel := context.WithTimeout(pctx, 6*time.Second)
		pr, err := fresh.Ping(warmCtx)
		cancel()
		if err != nil {
			// Fresh client could not reach peer either — keep current client
			// instead of blindly discarding potentially-recovering streams.
			go func(c *tailcat.Client) { _ = c.Close() }(fresh)
			return cur, false
		}
		curClient.Store(fresh)
		lastVerifyOK = time.Now()
		readyOnce.Store(true)
		triggerEndpointProbe()
		if cur != nil {
			// Graceful drain window before closing replaced client so finishing streams aren't abruptly RST'd.
			go func(old *tailcat.Client) {
				time.Sleep(3 * time.Second)
				_ = old.Close()
			}(cur)
		}
		emitJSONLine(map[string]any{
			"event":      "reconnected",
			"mode":       "fresh_client",
			"latency_ms": float64(pr.Latency.Microseconds()) / 1000.0,
		})
		return fresh, true
	}

	// SIGUSR1 (Unix) triggers non-destructive liveness verification + direct-path
	// discovery, falling back to a fresh client ONLY if the live tunnel is dead.
	wakeCh, stopWake := registerWakeSignal()
	defer stopWake()

	var listeners []net.Listener
	var wg sync.WaitGroup
	var announced []map[string]any

	for _, m := range mappings {
		ln, err := net.Listen("tcp", m.localAddr)
		if err != nil {
			for _, old := range listeners {
				_ = old.Close()
			}
			return setErr(errOut, fmt.Errorf("listen %s: %w", m.localAddr, err))
		}
		listeners = append(listeners, ln)
		announced = append(announced, map[string]any{
			"local":  ln.Addr().String(),
			"remote": m.remotePort,
		})
		connSem := make(chan struct{}, 256)
		wg.Add(1)
		go func(l net.Listener, remotePort uint16) {
			defer wg.Done()
			for {
				localConn, err := l.Accept()
				if err != nil {
					return
				}
				select {
				case connSem <- struct{}{}:
				default:
					_ = localConn.Close()
					continue
				}
				go func(c net.Conn) {
					defer func() {
						<-connSem
						c.Close()
					}()
					tuneLocalTCP(c)
					cl := curClient.Load()
					firstTimeout := 2500 * time.Millisecond
					if !readyOnce.Load() {
						firstTimeout = 8 * time.Second
					}
					dialCtx, cancel := context.WithTimeout(ctx, firstTimeout)
					remoteConn, err := cl.DialTCPPort(dialCtx, remotePort)
					cancel()
					if err == nil {
						readyOnce.Store(true)
					} else if ctx.Err() == nil && readyOnce.Load() {
						// Verify tunnel liveness before swapping; only replaces client if Ping fails.
						cl2, _ := recoverClient(ctx, cl, false)
						if cl2 != nil {
							retryCtx, rcancel := context.WithTimeout(ctx, 4*time.Second)
							remoteConn, err = cl2.DialTCPPort(retryCtx, remotePort)
							rcancel()
						}
					}
					if err != nil {
						return
					}
					defer remoteConn.Close()
					tailcat.ProxyConns(c, remoteConn)
				}(localConn)
			}
		}(ln, m.remotePort)
	}

	emitJSONLine(map[string]any{"forwarding": announced})

	// Dedicated SIGUSR1 goroutine so wake/recovery signals NEVER wait behind a
	// background DiscoPing or sleep timer.
	go func() {
		for {
			select {
			case <-ctx.Done():
				return
			case <-wakeCh:
				recoverClient(ctx, nil, true)
			}
		}
	}()

	// Eagerly warm up DERP + MeowHandshake + direct-UDP disco on startup so the
	// first HTTP/WebSocket request hits a hot WireGuard tunnel, immediately
	// re-probe when STUN/LAN endpoints arrive, and keep NAT pinholes warm.
	go func() {
		warmCtx, wcancel := context.WithTimeout(ctx, 8*time.Second)
		pr, err := curClient.Load().Ping(warmCtx)
		wcancel()
		if err == nil {
			readyOnce.Store(true)
			emitJSONLine(map[string]any{
				"event":      "ready",
				"latency_ms": float64(pr.Latency.Microseconds()) / 1000.0,
			})
		}

		lastDirect := false
		reported := false
		var lastProbe time.Time
		probePath := func(force bool) {
			if !force && time.Since(lastProbe) < 900*time.Millisecond {
				return
			}
			lastProbe = time.Now()
			cl := curClient.Load()
			if cl == nil {
				return
			}
			pctx, pcancel := context.WithTimeout(ctx, 3*time.Second)
			res, perr := cl.DiscoPing(pctx)
			pcancel()
			if perr != nil {
				return
			}
			direct := res.Endpoint != ""
			if !reported || direct != lastDirect {
				reported = true
				lastDirect = direct
				ev := "derp"
				if direct {
					ev = "direct"
				}
				emitJSONLine(map[string]any{
					"event":            ev,
					"direct":           direct,
					"endpoint":         res.Endpoint,
					"derp_region_id":   res.DERPRegionID,
					"derp_region_code": res.DERPRegionCode,
					"latency_ms":       float64(int64(res.LatencySeconds*100000)) / 100.0,
				})
			}
		}

		// Initial path probe (triggers TSMP + disco right away)
		probePath(true)

		// Event-driven direct-path upgrade as soon as STUN/LAN endpoints arrive,
		// plus calm 20s periodic DiscoPing (which keeps NAT pinholes alive!).
		ticker := time.NewTicker(20 * time.Second)
		defer ticker.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-endpointProbeCh:
				// Wait a tiny beat for peer's CallMeMaybe disco probes to cross, then verify direct upgrade!
				select {
				case <-ctx.Done():
					return
				case <-time.After(150 * time.Millisecond):
				}
				probePath(false)
				if !lastDirect {
					select {
					case <-ctx.Done():
						return
					case <-time.After(1200 * time.Millisecond):
					}
					probePath(false)
				}
			case <-ticker.C:
				probePath(true)
			}
		}
	}()

	<-ctx.Done()
	for _, ln := range listeners {
		_ = ln.Close()
	}
	wg.Wait()
	return setErr(errOut, nil)
}
