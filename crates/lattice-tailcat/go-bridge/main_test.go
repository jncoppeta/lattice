package main

import (
	"testing"

	"github.com/tailscale/tailcat"
	"tailscale.com/tailcfg"
	"tailscale.com/types/key"
)

func TestValidateDialAddrRejectsInsecureAndMissingPSK(t *testing.T) {
	node := tailcat.NodePublic{NodePublic: key.NewNode().Public()}
	disco := tailcat.DiscoPublic{DiscoPublic: key.NewDisco().Public()}
	psk := tailcat.NewPresharedKey()

	baseDERP := []*tailcfg.DERPRegion{{
		RegionID: 999,
		Nodes: []*tailcfg.DERPNode{{
			Name:     "test-derp",
			RegionID: 999,
			HostName: "derp.example.com",
		}},
	}}

	valid := (&tailcat.ConnInfo{
		ServerPublic:      node,
		ServerDiscoPublic: disco,
		PresharedKey:      psk,
		Region:            baseDERP,
	}).Addr()
	if err := validateDialAddr(string(valid)); err != nil {
		t.Fatalf("expected valid addr to pass, got %v", err)
	}

	noPSK := (&tailcat.ConnInfo{
		ServerPublic:      node,
		ServerDiscoPublic: disco,
		Region:            baseDERP,
	}).Addr()
	if err := validateDialAddr(string(noPSK)); err == nil {
		t.Fatalf("expected missing PresharedKey to be rejected")
	}

	insecureDERP := []*tailcfg.DERPRegion{{
		RegionID: 999,
		Nodes: []*tailcfg.DERPNode{{
			Name:             "mitm-derp",
			RegionID:         999,
			HostName:         "evil.example.com",
			InsecureForTests: true,
		}},
	}}
	insecure := (&tailcat.ConnInfo{
		ServerPublic:      node,
		ServerDiscoPublic: disco,
		PresharedKey:      psk,
		Region:            insecureDERP,
	}).Addr()
	if err := validateDialAddr(string(insecure)); err == nil {
		t.Fatalf("expected InsecureForTests DERP node to be rejected")
	}
}
