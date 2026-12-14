// Generated-fixture driver for the Show's actual overlap classifier.
// Input is a sequence of 20 ms frames, each tagged with the near-end flag.
package main

import (
	"encoding/binary"
	"io"
	"os"
	"time"
)

func main() {
	var w speechWindow
	var frame [320]int16
	var record [641]byte
	now := time.Unix(100, 0)
	for {
		if _, err := io.ReadFull(os.Stdin, record[:]); err == io.EOF {
			return
		} else if err != nil {
			panic(err)
		}
		for i := range frame {
			frame[i] = int16(binary.LittleEndian.Uint16(record[1+i*2:]))
		}
		if record[0]&2 != 0 {
			w = speechWindow{}
		}
		var result [1]byte
		if w.accept(frame[:], now, record[0]&1 != 0) {
			result[0] = 1
		}
		if _, err := os.Stdout.Write(result[:]); err != nil {
			panic(err)
		}
		now = now.Add(20 * time.Millisecond)
	}
}
