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
	"encoding/json"
	"fmt"
	"net"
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
)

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
			base = os.TempDir()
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
	if err := os.MkdirAll(filepath.Dir(c.path), 0o700); err != nil {
		return err
	}
	raw, err := json.Marshal(m)
	if err != nil {
		return err
	}
	tmp := c.path + ".tmp"
	if err := os.WriteFile(tmp, raw, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, c.path)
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

func loadOrCreateKey(path string, force bool) (key.NodePrivate, tailcat.PresharedKey, persistedKey, error) {
	var zeroPriv key.NodePrivate
	var zeroPSK tailcat.PresharedKey

	if !force && path != "" {
		if raw, err := os.ReadFile(path); err == nil {
			var pk persistedKey
			if err := json.Unmarshal(raw, &pk); err == nil && pk.PrivateKey != "" {
				var priv key.NodePrivate
				if err := priv.UnmarshalText([]byte(pk.PrivateKey)); err == nil && !priv.IsZero() {
					var psk tailcat.PresharedKey
					if pk.PresharedKey != "" {
						if err := psk.UnmarshalText([]byte(pk.PresharedKey)); err != nil || psk.IsZero() {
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
	privTxt, err := priv.MarshalText()
	if err != nil {
		return zeroPriv, zeroPSK, persistedKey{}, fmt.Errorf("marshal private key: %w", err)
	}
	pskTxt, err := psk.MarshalText()
	if err != nil {
		return zeroPriv, zeroPSK, persistedKey{}, fmt.Errorf("marshal preshared key: %w", err)
	}
	pk := persistedKey{
		PrivateKey:   string(privTxt),
		PublicKey:    priv.Public().String(),
		PresharedKey: string(pskTxt),
	}
	if path != "" {
		if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
			return zeroPriv, zeroPSK, persistedKey{}, fmt.Errorf("mkdir key dir: %w", err)
		}
		data, err := json.MarshalIndent(pk, "", "  ")
		if err != nil {
			return zeroPriv, zeroPSK, persistedKey{}, err
		}
		if err := os.WriteFile(path, append(data, '\n'), 0o600); err != nil {
			return zeroPriv, zeroPSK, persistedKey{}, fmt.Errorf("write key file: %w", err)
		}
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
	if timeoutMs <= 0 {
		timeoutMs = 10000
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Duration(timeoutMs)*time.Millisecond)
	defer cancel()

	cl := &tailcat.Client{
		Server:       tailcat.Addr(addr),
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
	priv, psk, _, err := loadOrCreateKey(keyPath, regenerate != 0)
	if err != nil {
		return setErr(errOut, err)
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	srv := &tailcat.Server{
		Key:          priv,
		PresharedKey: psk,
		Logf:         logger.Discard,
		ListenPort:   udpListenPort(),
		DERPMapCache: defaultDERPMapCache(),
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
		wg.Add(1)
		go func(l net.Listener, dest string) {
			defer wg.Done()
			for {
				conn, err := l.Accept()
				if err != nil {
					return
				}
				go func(remote net.Conn) {
					defer remote.Close()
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
	newClient := func() *tailcat.Client {
		return &tailcat.Client{
			Server:       tailcat.Addr(addr),
			Logf:         tcLogf,
			ListenPort:   udpListenPort(),
			DERPMapCache: derpCache,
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

	// Singleflight recovery: only swaps if `failedClient` is still the current
	// client (so concurrent failed dials share ONE swap). Keeps local TCP ports
	// continuously open while swapping to a fresh WireGuard/ephemeral identity.
	var recoverMu sync.Mutex
	var lastRecover time.Time
	recoverClient := func(pctx context.Context, failedClient *tailcat.Client, forceSwap bool) *tailcat.Client {
		recoverMu.Lock()
		defer recoverMu.Unlock()
		cur := curClient.Load()
		if failedClient != nil && cur != failedClient {
			return cur
		}
		if !forceSwap && time.Since(lastRecover) < 300*time.Millisecond {
			return cur
		}
		lastRecover = time.Now()
		fresh := newClient()
		warmCtx, cancel := context.WithTimeout(pctx, 5*time.Second)
		pr, err := fresh.Ping(warmCtx)
		cancel()
		curClient.Store(fresh)
		if cur != nil {
			go func(c *tailcat.Client) { _ = c.Close() }(cur)
		}
		if err == nil {
			readyOnce.Store(true)
			emitJSONLine(map[string]any{
				"event":      "reconnected",
				"mode":       "fresh_client",
				"latency_ms": float64(pr.Latency.Microseconds()) / 1000.0,
			})
		}
		return fresh
	}

	// SIGUSR1 triggers immediate recovery + direct path discovery (sent by
	// machine-supervisor on host wake or transient probe failure).
	wakeCh := make(chan os.Signal, 2)
	signal.Notify(wakeCh, syscall.SIGUSR1)
	defer signal.Stop(wakeCh)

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
		wg.Add(1)
		go func(l net.Listener, remotePort uint16) {
			defer wg.Done()
			for {
				localConn, err := l.Accept()
				if err != nil {
					return
				}
				go func(c net.Conn) {
					defer c.Close()
					tuneLocalTCP(c)
					cl := curClient.Load()
					firstTimeout := 750 * time.Millisecond
					if !readyOnce.Load() {
						firstTimeout = 8 * time.Second
					}
					dialCtx, cancel := context.WithTimeout(ctx, firstTimeout)
					remoteConn, err := cl.DialTCPPort(dialCtx, remotePort)
					cancel()
					if err == nil {
						readyOnce.Store(true)
					} else if ctx.Err() == nil && readyOnce.Load() {
						// Remote server may have restarted (dropping our old WG peer key).
						// Swap to a fresh Client transparently and retry immediately!
						cl2 := recoverClient(ctx, cl, false)
						retryCtx, rcancel := context.WithTimeout(ctx, 5*time.Second)
						remoteConn, err = cl2.DialTCPPort(retryCtx, remotePort)
						rcancel()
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
	// background DiscoPing or sleep timer — reconnects fire in ~200ms!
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
	// first HTTP/WebSocket request hits a hot WireGuard tunnel, and keep NAT
	// pinholes alive with low-overhead periodic disco pings.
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
		probePath := func() {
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

		// Aggressive initial direct-path promotion, then calm 20s keepalive.
		for i := 0; i < 4 && ctx.Err() == nil && !lastDirect; i++ {
			probePath()
			if lastDirect {
				break
			}
			select {
			case <-ctx.Done():
				return
			case <-time.After(1500 * time.Millisecond):
			}
		}

		ticker := time.NewTicker(20 * time.Second)
		defer ticker.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
				probePath()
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
