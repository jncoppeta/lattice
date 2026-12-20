//go:build !windows

package main

import (
	"os"
	"os/signal"
	"syscall"
)

func registerWakeSignal() (chan os.Signal, func()) {
	ch := make(chan os.Signal, 2)
	signal.Notify(ch, syscall.SIGUSR1)
	return ch, func() { signal.Stop(ch) }
}
