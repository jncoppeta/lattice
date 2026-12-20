//go:build windows

package main

import "os"

func registerWakeSignal() (chan os.Signal, func()) {
	ch := make(chan os.Signal, 2)
	return ch, func() {}
}
