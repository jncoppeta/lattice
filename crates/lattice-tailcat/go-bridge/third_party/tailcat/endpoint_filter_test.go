package tailcat

import (
	"net/netip"
	"testing"

	"tailscale.com/tailcfg"
)

func TestAllowAdvertisedEndpointBlocksLanAndPrivateAddresses(t *testing.T) {
	cases := []struct {
		name string
		ep   tailcfg.Endpoint
		want bool
	}{
		{"public_stun_v4", tailcfg.Endpoint{Addr: netip.MustParseAddrPort("198.51.100.22:3478"), Type: tailcfg.EndpointSTUN}, true},
		{"public_stun_v6", tailcfg.Endpoint{Addr: netip.MustParseAddrPort("[2001:db8::1]:3478"), Type: tailcfg.EndpointSTUN}, true},
		{"local_type_even_public_ip", tailcfg.Endpoint{Addr: netip.MustParseAddrPort("198.51.100.22:3478"), Type: tailcfg.EndpointLocal}, false},
		{"rfc1918_172_16", tailcfg.Endpoint{Addr: netip.MustParseAddrPort("172.16.100.11:3478"), Type: tailcfg.EndpointSTUN}, false},
		{"rfc1918_192_168", tailcfg.Endpoint{Addr: netip.MustParseAddrPort("192.168.1.50:3478"), Type: tailcfg.EndpointSTUN}, false},
		{"rfc1918_10", tailcfg.Endpoint{Addr: netip.MustParseAddrPort("10.0.0.5:3478"), Type: tailcfg.EndpointSTUN}, false},
		{"cgnat_100_64", tailcfg.Endpoint{Addr: netip.MustParseAddrPort("100.64.0.10:3478"), Type: tailcfg.EndpointSTUN}, false},
		{"link_local_v4", tailcfg.Endpoint{Addr: netip.MustParseAddrPort("169.254.1.2:3478"), Type: tailcfg.EndpointSTUN}, false},
		{"link_local_v6", tailcfg.Endpoint{Addr: netip.MustParseAddrPort("[fe80::1]:3478"), Type: tailcfg.EndpointSTUN}, false},
		{"loopback", tailcfg.Endpoint{Addr: netip.MustParseAddrPort("127.0.0.1:3478"), Type: tailcfg.EndpointSTUN}, false},
	}
	for _, tc := range cases {
		if got := allowAdvertisedEndpoint(tc.ep); got != tc.want {
			t.Fatalf("%s (%v): got %v, want %v", tc.name, tc.ep, got, tc.want)
		}
	}
}
