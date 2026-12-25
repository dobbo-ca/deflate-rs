package main

import (
	"bytes"
	"compress/zlib"
	"errors"
	"os"
	"path/filepath"
	"strings"

	deflate "github.com/dobbo-ca/deflate-go"
	dzlib "github.com/dobbo-ca/deflate-go/zlib"
)

// compress applies predictor 2 (when pred is 2) to a copy of pix, w samples of c channels per
// row, then zlib-compresses it at level.
func compress(pix []byte, w, c, pred, level int) ([]byte, error) {
	if pred == 2 {
		p := append([]byte(nil), pix...)
		row := w * c
		for y := 0; y+row <= len(p); y += row {
			for i := row - 1; i >= c; i-- {
				p[y+i] -= p[y+i-c]
			}
		}
		pix = p
	}
	var b bytes.Buffer
	zw, err := zlib.NewWriterLevel(&b, level)
	if err != nil {
		return nil, err
	}
	if _, err := zw.Write(pix); err != nil {
		return nil, err
	}
	if err := zw.Close(); err != nil {
		return nil, err
	}
	return b.Bytes(), nil
}

// qlarge writes the bench's large stream: the outputs of the fixtures that decode, in name
// order and repeated, up to 64 MiB, zlib level 6 (compress/zlib).
func qlarge(fixtures, out string) error {
	fx, err := os.ReadDir(fixtures)
	if err != nil {
		return err
	}
	var parts [][]byte
	for _, f := range fx {
		name := f.Name()
		if strings.Contains(name, "@") || !(strings.HasSuffix(name, ".zlib") || strings.HasSuffix(name, ".raw.deflate")) {
			continue
		}
		data, err := os.ReadFile(filepath.Join(fixtures, name))
		if err != nil {
			return err
		}
		var b []byte
		if strings.HasSuffix(name, ".zlib") {
			b, err = dzlib.Decode(nil, data)
		} else {
			b, err = deflate.Decode(nil, data)
		}
		if err == nil && len(b) > 0 {
			parts = append(parts, b)
		}
	}
	if len(parts) == 0 {
		return errors.New("qlarge: no fixture decodes")
	}
	const size = 64 << 20
	pix := make([]byte, 0, size)
	for i := 0; len(pix) < size; i++ {
		p := parts[i%len(parts)]
		pix = append(pix, p[:min(len(p), size-len(pix))]...)
	}
	z, err := compress(pix, len(pix), 1, 1, 6)
	if err != nil {
		return err
	}
	return os.WriteFile(out, z, 0o644)
}
