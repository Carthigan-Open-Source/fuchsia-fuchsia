// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

const (
	qmpTimeout = 30 * time.Second
	// Linux sockaddr_un.sun_path holds 108 bytes including the trailing NUL;
	// fall back to /tmp slightly below that limit.
	sunPathFallbackLen   = 100
	maxUnixSocketPathLen = 108
)

type qmpClient struct {
	conn    net.Conn
	reader  *bufio.Reader
	deleted map[string]int
}

type qmpMessage struct {
	QMP    json.RawMessage `json:"QMP"`
	Return json.RawMessage `json:"return"`
	Error  *struct {
		Class string `json:"class"`
		Desc  string `json:"desc"`
	} `json:"error"`
	Event string `json:"event"`
	Data  struct {
		Device string `json:"device"`
	} `json:"data"`
	raw string
}

func newQMPSocketPath(t *testing.T) string {
	t.Helper()
	dir, err := os.MkdirTemp("", "xhci-qmp-*")
	if err != nil {
		t.Fatal(err)
	}
	sockPath := filepath.Join(dir, "qmp.sock")
	// Fall back to /tmp when TMPDIR is too long for sun_path or contains a
	// comma, which QEMU treats as a -qmp option separator.
	if len(sockPath) >= sunPathFallbackLen || strings.Contains(sockPath, ",") {
		_ = os.RemoveAll(dir)
		dir, err = os.MkdirTemp("/tmp", "xhci-qmp-*")
		if err != nil {
			t.Fatal(err)
		}
		sockPath = filepath.Join(dir, "qmp.sock")
	}
	if len(sockPath) >= maxUnixSocketPathLen {
		_ = os.RemoveAll(dir)
		t.Fatalf("QMP socket path %q exceeds Linux sun_path limit", sockPath)
	}
	t.Cleanup(func() { _ = os.RemoveAll(dir) })
	return sockPath
}

func qmpDeadline(t *testing.T, op string) time.Time {
	t.Helper()
	timeout := cappedTimeout(t, qmpTimeout)
	if timeout <= 0 {
		t.Fatalf("no time remaining before test deadline for QMP %s", op)
	}
	return time.Now().Add(timeout)
}

func dialQMP(t *testing.T, sockPath string) *qmpClient {
	t.Helper()
	deadline := qmpDeadline(t, "dial "+sockPath)
	var conn net.Conn
	var err error
	for {
		remaining := time.Until(deadline)
		if remaining <= 0 {
			t.Fatalf("timed out dialing QMP socket %s: %v", sockPath, err)
		}
		conn, err = net.DialTimeout("unix", sockPath, min(time.Second, remaining))
		if err == nil {
			break
		}
		remaining = time.Until(deadline)
		if remaining <= 0 {
			t.Fatalf("timed out dialing QMP socket %s: %v", sockPath, err)
		}
		time.Sleep(min(50*time.Millisecond, remaining))
	}
	t.Cleanup(func() { _ = conn.Close() })

	c := &qmpClient{
		conn:    conn,
		reader:  bufio.NewReader(conn),
		deleted: make(map[string]int),
	}
	greeting, err := c.readMessage(deadline)
	if err != nil {
		t.Fatalf("reading QMP greeting from %s: %v", sockPath, err)
	}
	if greeting.QMP == nil {
		t.Fatalf("expected QMP greeting, got %s", greeting.raw)
	}
	c.execute(t, "qmp_capabilities", nil)
	return c
}

func (c *qmpClient) readMessage(deadline time.Time) (qmpMessage, error) {
	if err := c.conn.SetReadDeadline(deadline); err != nil {
		return qmpMessage{}, fmt.Errorf("setting QMP read deadline: %w", err)
	}
	line, err := c.reader.ReadBytes('\n')
	if err != nil {
		return qmpMessage{}, fmt.Errorf("reading QMP message: %w", err)
	}
	raw := strings.TrimSpace(string(line))
	var msg qmpMessage
	if err := json.Unmarshal(line, &msg); err != nil {
		return qmpMessage{}, fmt.Errorf("decoding QMP message %q: %w", raw, err)
	}
	msg.raw = raw
	if msg.Event == "DEVICE_DELETED" && msg.Data.Device != "" {
		c.deleted[msg.Data.Device]++
	}
	return msg, nil
}

func (c *qmpClient) execute(t *testing.T, cmd string, args map[string]any) {
	t.Helper()
	req := struct {
		Execute   string         `json:"execute"`
		Arguments map[string]any `json:"arguments,omitempty"`
	}{
		Execute:   cmd,
		Arguments: args,
	}
	payload, err := json.Marshal(req)
	if err != nil {
		t.Fatalf("marshaling QMP %s (args=%v): %v", cmd, args, err)
	}
	payload = append(payload, '\n')

	deadline := qmpDeadline(t, cmd)
	if err := c.conn.SetWriteDeadline(deadline); err != nil {
		t.Fatalf("setting QMP write deadline for %s (args=%v): %v", cmd, args, err)
	}
	if _, err := c.conn.Write(payload); err != nil {
		t.Fatalf("writing QMP %s (args=%v): %v", cmd, args, err)
	}
	for {
		msg, err := c.readMessage(deadline)
		if err != nil {
			t.Fatalf("waiting for QMP %s (args=%v) reply: %v", cmd, args, err)
		}
		if msg.Event != "" {
			continue
		}
		if msg.Error != nil {
			t.Fatalf("QMP %s (args=%v) failed (%s): %s", cmd, args, msg.Error.Class, msg.Error.Desc)
		}
		if msg.Return != nil {
			return
		}
		t.Fatalf("unexpected QMP message waiting for %s (args=%v) reply: %s", cmd, args, msg.raw)
	}
}

func (c *qmpClient) deviceAdd(t *testing.T, args map[string]any) {
	t.Helper()
	c.execute(t, "device_add", args)
}

// deviceDel requests removal of id and waits for DEVICE_DELETED on id (and any
// downstream devices unparented with it) before returning, so callers can
// safely reuse the same ID and port.
func (c *qmpClient) deviceDel(t *testing.T, id string, extraDeleted ...string) {
	t.Helper()
	wantIDs := append([]string{id}, extraDeleted...)
	before := make(map[string]int, len(wantIDs))
	for _, wantID := range wantIDs {
		before[wantID] = c.deleted[wantID]
	}
	c.execute(t, "device_del", map[string]any{"id": id})

	deadline := qmpDeadline(t, "DEVICE_DELETED for "+id)
	for {
		var missing []string
		for _, wantID := range wantIDs {
			if c.deleted[wantID] <= before[wantID] {
				missing = append(missing, wantID)
			}
		}
		if len(missing) == 0 {
			return
		}
		if _, err := c.readMessage(deadline); err != nil {
			t.Fatalf("waiting for QMP DEVICE_DELETED after device_del %q (missing=%v): %v", id, missing, err)
		}
	}
}
