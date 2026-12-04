package main

import (
	"bufio"
	"bytes"
	"compress/flate"
	"compress/zlib"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
)

// The encoder parity check (docs/parity.md, "The encoder"): encodeGen writes raw inputs,
// encodeDir compresses each with compress/flate and compress/zlib at every level and writes one
// manifest line per input, operation and level: "<name>.<op>-l<level> out <len> <fnv64a-hex>" (the
// compressed bytes). examples/encode_oracle.rs does the same with the Rust crate.

// encodeSizes are the input sizes: around the 13-byte and 128-byte limits of the fast encoders,
// the 32 KiB window and the 64 KiB block, and one of more than a megabyte (for some kinds).
var encodeSizes = []int{0, 1, 2, 3, 12, 13, 14, 31, 32, 33, 100, 127, 128, 129, 1000,
	32767, 32768, 32769, 65534, 65535, 65536, 65537, 100000, 1<<20 + 13}

var encodeKinds = []string{"text", "zeros", "random", "runs", "period", "image", "mixed"}

var encodeWords = []string{"the", "quick", "brown", "fox", "jumps", "over", "lazy", "dog",
	"and", "then", "some", "more", "compression", "window", "literal", "match", "offset"}

func encodeData(kind string, r *rng, n int) []byte {
	b := make([]byte, 0, n+512)
	switch kind {
	case "text":
		for len(b) < n {
			b = append(b, encodeWords[r.intn(len(encodeWords))]...)
			b = append(b, ' ')
		}
	case "zeros":
		b = make([]byte, n)
	case "random":
		b = r.bytes(n)
	case "runs":
		for len(b) < n {
			b = append(b, bytes.Repeat([]byte{byte(r.next())}, 1+r.intn(300))...)
		}
	case "period":
		for i := 0; i < n; i++ {
			b = append(b, byte(i%251))
		}
	case "image":
		for i := 0; i < n; i++ {
			x, y, noise := i%300, i/300, 0
			if r.intn(8) == 0 {
				noise = r.intn(4)
			}
			b = append(b, byte(x/3+y+noise))
		}
	default:
		b = genData(r, n)
	}
	return b[:n]
}

// encodeGen writes the inputs "<kind>-<size>.bin" into dir. The megabyte size is for the kinds
// that compress at different speeds, not for all.
func encodeGen(dir string) error {
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}
	r := seed("encode")
	for _, kind := range encodeKinds {
		for _, n := range encodeSizes {
			if n > 100000 && kind != "text" && kind != "random" && kind != "mixed" {
				continue
			}
			name := fmt.Sprintf("%s-%d.bin", kind, n)
			if err := os.WriteFile(filepath.Join(dir, name), encodeData(kind, r, n), 0o644); err != nil {
				return err
			}
		}
	}
	return nil
}

// encWriter is what compress/flate and compress/zlib writers have in common.
type encWriter interface {
	io.WriteCloser
	Flush() error
}

// encodeOps are the operations: one Write, writes of 1000 bytes, and a Flush after a third.
var encodeOps = []struct{ name, mode string }{
	{"flate", ""}, {"flate-c", "c"}, {"flate-s", "s"}, {"zlib", ""}, {"zlib-s", "s"},
}

func encodeOne(data []byte, level int, zl bool, mode string) ([]byte, error) {
	var buf bytes.Buffer
	var w encWriter
	var err error
	if zl {
		w, err = zlib.NewWriterLevel(&buf, level)
	} else {
		w, err = flate.NewWriter(&buf, level)
	}
	if err != nil {
		return nil, err
	}
	switch mode {
	case "c":
		for p := data; len(p) > 0; {
			n := min(len(p), 1000)
			if _, err := w.Write(p[:n]); err != nil {
				return nil, err
			}
			p = p[n:]
		}
	case "s":
		k := len(data) / 3
		if _, err := w.Write(data[:k]); err != nil {
			return nil, err
		}
		if err := w.Flush(); err != nil {
			return nil, err
		}
		if _, err := w.Write(data[k:]); err != nil {
			return nil, err
		}
	default:
		if _, err := w.Write(data); err != nil {
			return nil, err
		}
	}
	if err := w.Close(); err != nil {
		return nil, err
	}
	return buf.Bytes(), nil
}

func encodeDir(in, manifest string) error {
	files, err := os.ReadDir(in) // sorted by name, bytewise
	if err != nil {
		return err
	}
	mf, err := os.Create(manifest)
	if err != nil {
		return err
	}
	defer mf.Close()
	w := bufio.NewWriterSize(mf, 1<<20)
	for _, f := range files {
		if f.IsDir() {
			continue
		}
		data, err := os.ReadFile(filepath.Join(in, f.Name()))
		if err != nil {
			return err
		}
		for level := flate.HuffmanOnly; level <= flate.BestCompression; level++ {
			for _, op := range encodeOps {
				out, err := encodeOne(data, level, strings.HasPrefix(op.name, "zlib"), op.mode)
				if err != nil {
					return err
				}
				fmt.Fprintf(w, "%s.%s-l%d out %d %016x\n", f.Name(), op.name, level, len(out), fnv64(out))
			}
		}
	}
	return w.Flush()
}
