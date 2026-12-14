package main

import (
	"encoding/binary"
	"io"
	"os"
	"time"
)

func main() {
	var w wakeInput
	var raw [640]byte
	var pcm [320]int16
	var dst [640]byte
	at := time.Unix(123, 0)
	for {
		if _, err := io.ReadFull(os.Stdin, raw[:]); err != nil {
			return
		}
		for i := range pcm {
			pcm[i] = int16(binary.LittleEndian.Uint16(raw[2*i:]))
		}
		if w.encode(dst[:], pcm[:], at) {
			os.Stdout.Write([]byte{1})
		} else {
			os.Stdout.Write([]byte{0})
		}
		os.Stdout.Write(dst[:])
		at = at.Add(20 * time.Millisecond)
	}
}
