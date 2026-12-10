// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package repo

import (
	"encoding/hex"
	"encoding/json"
	"errors"
	"time"
)

const KeyTypeEd25519 = "ed25519"

// Signed represents the top-level TUF metadata envelope.
type Signed struct {
	Signed     json.RawMessage `json:"signed"`
	Signatures json.RawMessage `json:"signatures,omitempty"`
}

// Root represents the signed portion of TUF root.json metadata.
type Root struct {
	Type               string                `json:"_type"`
	SpecVersion        string                `json:"spec_version"`
	Version            int                   `json:"version"`
	Expires            time.Time             `json:"expires"`
	Keys               map[string]*PublicKey `json:"keys"`
	Roles              map[string]*Role      `json:"roles"`
	ConsistentSnapshot bool                  `json:"consistent_snapshot"`
}

// PublicKey represents a key entry in TUF root.json metadata.
type PublicKey struct {
	Type       string          `json:"keytype"`
	Scheme     string          `json:"scheme"`
	Algorithms []string        `json:"keyid_hash_algorithms,omitempty"`
	Value      json.RawMessage `json:"keyval"`
}

// Role represents a role entry in TUF root.json metadata.
type Role struct {
	KeyIDs    []string `json:"keyids"`
	Threshold int      `json:"threshold"`
}

// HexBytes unmarshals and marshals hex-encoded byte strings in TUF metadata.
type HexBytes []byte

func (b *HexBytes) UnmarshalJSON(data []byte) error {
	if len(data) < 2 || len(data)%2 != 0 || data[0] != '"' || data[len(data)-1] != '"' {
		return errors.New("tuf: invalid JSON hex bytes")
	}
	res := make([]byte, hex.DecodedLen(len(data)-2))
	if _, err := hex.Decode(res, data[1:len(data)-1]); err != nil {
		return err
	}
	*b = res
	return nil
}

func (b HexBytes) MarshalJSON() ([]byte, error) {
	res := make([]byte, hex.EncodedLen(len(b))+2)
	res[0] = '"'
	res[len(res)-1] = '"'
	hex.Encode(res[1:], b)
	return res, nil
}

func (b HexBytes) String() string {
	return hex.EncodeToString(b)
}
