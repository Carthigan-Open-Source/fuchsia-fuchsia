// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package targets

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"strings"
	"sync/atomic"
	"time"

	"go.fuchsia.dev/fuchsia/tools/botanist"
	botanistconstants "go.fuchsia.dev/fuchsia/tools/botanist/constants"
	"go.fuchsia.dev/fuchsia/tools/lib/iomisc"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
	"go.fuchsia.dev/fuchsia/tools/lib/retry"
	"go.fuchsia.dev/fuchsia/tools/lib/serial"
	serialconstants "go.fuchsia.dev/fuchsia/tools/lib/serial/constants"
	"go.fuchsia.dev/fuchsia/tools/lib/subprocess"
	"go.fuchsia.dev/fuchsia/tools/net/netboot"
	"go.fuchsia.dev/fuchsia/tools/net/sshutil"
	testrunnerconstants "go.fuchsia.dev/fuchsia/tools/testing/testrunner/constants"

	"golang.org/x/crypto/ssh"
)

const (
	// Command to dump the zircon debug log over serial.
	dlogCmd = "\ndlog\n"

	// String to look for in serial log that indicates system booted. From
	// https://cs.opensource.google/fuchsia/fuchsia/+/main:zircon/kernel/top/main.cc;l=116;drc=6a0fd696cde68b7c65033da57ab911ee5db75064
	bootedLogSignature = "welcome to Zircon"

	// Idling in fastboot
	fastbootIdleSignature = "USB RESET"

	// Timeout for the overall "recover device by hard power-cycling and
	// forcing into fastboot" flow
	hardRecoveryTimeoutSecs = 60

	// Timeout to observe fastbootIdleSignature before proceeding anyway
	// after hard power cycle
	fastbootIdleWaitTimeoutSecs = 10
)

// DeviceConfig contains the static properties of a target device.
type DeviceConfig struct {
	// SerialNumber is the serial number of the device. If set, botanist
	// flashes the device over USB fastboot, selecting it by this serial
	// number, unless TCPFastboot is set.
	//
	// The JSON key is "fastboot_sernum" for historical reasons: fastboot was
	// originally the only tool that used this field.
	SerialNumber string `json:"fastboot_sernum"`

	// Network is the network properties of the target.
	Network NetworkProperties `json:"network"`

	// SSHKeys are the default system keys to be used with the device.
	SSHKeys []string `json:"keys,omitempty"`

	// Serial is the path to the device file for serial i/o.
	Serial string `json:"serial,omitempty"`

	// SerialMux is the path to the device's serial multiplexer.
	SerialMux string `json:"serial_mux,omitempty"`

	// PDU is an optional reference to the power distribution unit controlling
	// power delivery to the target. This will not always be present.
	PDU *targetPDU `json:"pdu,omitempty"`

	// MaxFlashAttempts is an optional integer indicating the number of
	// attempts we will make to provision this device via flashing.  If not
	// present, we will assume its value to be 1.  It should only be set >1
	// for hardware types which have silicon bugs which make flashing
	// unreliable in a way that we cannot address with any other means.
	// Other failure modes should be resolved by fixing the source of the
	// failure, not papering over it with retries.
	MaxFlashAttempts int `json:"max_flash_attempts,omitempty"`

	// TCPFastboot is an optional bool that tells botanist whether
	// a device idles in TCP fastboot or not. Botanist uses TCP
	// ffx commands to flash devices in fastboot TCP as opposed to
	// devices in USB fastboot. This distinction is important for
	// botanist to determine which commands to use to flash devices
	// in fastboot.
	TCPFastboot bool `json:"tcp_fastboot,omitempty"`

	// Metadata for a monsoon device attached to test device
	Monsoon *targetMonsoon `json:"monsoon,omitempty"`

	// SkipFlashPartitions is an optional list of base partition names
	// (without slot suffix, e.g. "gdmc") that botanist should not flash,
	// leaving the images already on the device in place. Used for lab
	// devices whose infrastructure depends on custom firmware that the
	// product bundle would otherwise overwrite.
	SkipFlashPartitions []string `json:"skip_flash_partitions,omitempty"`
}

// usesFastboot reports whether botanist flashes the device with fastboot
// (over TCP if TCPFastboot is set, otherwise over USB selected by
// SerialNumber) instead of paving it.
func (c DeviceConfig) usesFastboot() bool {
	return c.SerialNumber != "" || c.TCPFastboot
}

// NetworkProperties are the static network properties of a target.
type NetworkProperties struct {
	// Nodename is the hostname of the device that we want to boot on.
	Nodename string `json:"nodename"`

	// IPv4Addr is the IPv4 address, if statically given. If not provided, it may be
	// resolved via the netstack's mDNS server.
	IPv4Addr string `json:"ipv4"`
}

// LoadDeviceConfigs unmarshals a slice of device configs from a given file.
func LoadDeviceConfigs(path string) ([]DeviceConfig, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("failed to read device properties file %q", path)
	}

	var configs []DeviceConfig
	if err := json.Unmarshal(data, &configs); err != nil {
		return nil, fmt.Errorf("failed to unmarshal configs: %w", err)
	}
	return configs, nil
}

// Device represents a physical Fuchsia device.
type Device struct {
	*genericFuchsiaTarget
	config            DeviceConfig
	opts              Options
	signers           []ssh.Signer
	serial            io.ReadWriteCloser
	stopping          uint32
	usbAddr           string
	usbSocketPath     string
	usbDiagInFastboot atomic.Bool
}

var _ FuchsiaTarget = (*Device)(nil)

// NewDevice returns a new device target with a given configuration.
func NewDevice(ctx context.Context, config DeviceConfig, opts Options) (*Device, error) {
	// If an SSH key is specified in the options, prepend it the configs list so that it
	// corresponds to the authorized key that would be paved.
	if opts.SSHKey != "" {
		config.SSHKeys = append([]string{opts.SSHKey}, config.SSHKeys...)
	}
	signers, err := parseOutSigners(config.SSHKeys)
	if err != nil {
		return nil, fmt.Errorf("could not parse out signers from private keys: %w", err)
	}
	var s io.ReadWriteCloser
	if config.SerialMux != "" {
		if !config.usesFastboot() {
			s, err = serial.NewSocket(ctx, config.SerialMux)
			if err != nil {
				return nil, fmt.Errorf("unable to open: %s: %w", config.SerialMux, err)
			}
		} else {
			// We don't want to wait for the console to be ready if the device
			// is idling in Fastboot, as Fastboot does not have an interactive
			// serial console.
			s, err = serial.NewSocketWithIOTimeout(ctx, config.SerialMux, 2*time.Minute, false)
			if err != nil {
				return nil, fmt.Errorf("unable to open: %s: %w", config.SerialMux, err)
			}
		}
		// After we've made a serial connection to determine the device is ready,
		// we should close this socket since it is no longer needed. New interactions
		// with the device over serial will create new connections with the serial mux.
		s.Close()
		s = nil
	} else if config.Serial != "" {
		s, err = serial.Open(config.Serial)
		if err != nil {
			return nil, fmt.Errorf("unable to open %s: %w", config.Serial, err)
		}
	}
	base, err := newGenericFuchsia(ctx, config.Network.Nodename, config.SerialMux, config.SSHKeys, s)
	if err != nil {
		return nil, err
	}
	return &Device{
		genericFuchsiaTarget: base,
		config:               config,
		opts:                 opts,
		signers:              signers,
		serial:               s,
	}, nil
}

// Nodename returns the configured name of the node, falling back to any
// nodename discovered at runtime once booted.
func (t *Device) Nodename() string {
	if t.config.Network.Nodename != "" {
		return t.config.Network.Nodename
	}
	return t.nodename
}

// SerialNumber returns the serial number configured for the device, falling back
// to any serial number discovered at runtime once booted.
func (t *Device) SerialNumber() string {
	if t.config.SerialNumber != "" {
		return t.config.SerialNumber
	}
	return t.serialNum
}

// SetUSBConfig records the ffx usb-driver socket path and discovered USB
// target address (usb:cid:<cid>) for the device.
func (t *Device) SetUSBConfig(socketPath, usbAddr string) {
	t.usbSocketPath = socketPath
	t.usbAddr = usbAddr
}

// USBSocketPath returns the path to the ffx usb-driver socket for the device.
func (t *Device) USBSocketPath() string {
	return t.usbSocketPath
}

// USBAddress returns the discovered USB target address (usb:cid:<cid>) for the device.
func (t *Device) USBAddress() string {
	return t.usbAddr
}

// Serial returns the serial device associated with the target for serial i/o.
func (t *Device) Serial() io.ReadWriteCloser {
	return t.serial
}

// IPv4 returns the IPv4 address of the device.
func (t *Device) IPv4() (net.IP, error) {
	return net.ParseIP(t.config.Network.IPv4Addr), nil
}

// IPv6 returns the IPv6 of the device.
// TODO(rudymathu): Re-enable mDNS resolution of IPv6 once it is no longer
// flaky on hardware.
func (t *Device) IPv6() (*net.IPAddr, error) {
	return nil, nil
}

// SSHKey returns the private SSH key path associated with the authorized key to be paved.
func (t *Device) SSHKey() string {
	return t.config.SSHKeys[0]
}

// SSHClient returns an SSH client connected to the device.
func (t *Device) SSHClient() (*sshutil.Client, error) {
	addr, err := t.IPv4()
	if err != nil {
		return nil, err
	}
	return t.sshClient(&net.IPAddr{IP: addr}, "device")
}

// Start starts the device target.
func (t *Device) Start(ctx context.Context, args []string, pbPath string, isBootTest bool) error {
	t.usbDiagInFastboot.Store(false)
	serialSocketPath := t.SerialSocketPath()

	// Set up log listener and dump kernel output to stdout.
	l, err := netboot.NewLogListener(t.Nodename())
	if err != nil {
		return fmt.Errorf("cannot listen: %w", err)
	}
	stdout, _, flush := botanist.NewStdioWriters(ctx, "device")
	defer flush()
	go func() {
		defer l.Close()
		for atomic.LoadUint32(&t.stopping) == 0 {
			data, err := l.Listen()
			if err != nil {
				continue
			}
			if _, err := stdout.Write([]byte(data)); err != nil {
				logger.Warningf(ctx, "failed to write log to stdout: %s, data: %s", err, data)
			}
		}
	}()

	// Get authorized keys from the ssh signers.
	// We cannot have signers in netboot because there is no notion
	// of a hardware backed key when you are not booting from disk
	var authorizedKeys []byte
	if !t.opts.Netboot {
		if len(t.signers) > 0 {
			for _, s := range t.signers {
				authorizedKey := ssh.MarshalAuthorizedKey(s.PublicKey())
				authorizedKeys = append(authorizedKeys, authorizedKey...)
			}
		}
	}

	bootedLogChan := make(chan error, 1)
	bootWaitCtx, cancelBootWait := context.WithCancel(ctx)
	defer cancelBootWait()
	if serialSocketPath != "" {
		// Start searching for the string before we reboot, otherwise we can miss it.
		go func() {
			logger.Debugf(ctx, "watching serial for string that indicates device has booted: %q", bootedLogSignature)
			socket, err := net.Dial("unix", serialSocketPath)
			if err != nil {
				bootedLogChan <- fmt.Errorf("%s: %w", serialconstants.FailedToOpenSerialSocketMsg, err)
				return
			}
			// Close the socket when bootWaitCtx is canceled (on Start exit or parent
			// cancellation) so a blocked Read unblocks and the goroutine exits cleanly.
			stopClose := context.AfterFunc(bootWaitCtx, func() {
				_ = socket.Close()
			})
			defer func() {
				// unregister the AfterFunc
				stopClose()
				_ = socket.Close()
			}()
			// Use context.WithoutCancel so ReadUntilMatchString relies solely on socket
			// closure above to unblock, avoiding the data race on buf and lastReadSize
			// in iomisc.ReadUntilMatch when context cancellation races with an active Read.
			_, err = iomisc.ReadUntilMatchString(context.WithoutCancel(ctx), socket, bootedLogSignature)
			if ctx.Err() != nil {
				err = ctx.Err()
			}
			bootedLogChan <- err
		}()
	}

	// Boot Fuchsia.
	if t.config.usesFastboot() {
		maxAllowedAttempts := max(t.config.MaxFlashAttempts, 1)
		target, tcpFlash, err := t.resolveFastbootTransport()
		if err != nil {
			return err
		}
		t.ffx.SetTarget(target)
		for attempt := 1; attempt <= maxAllowedAttempts; attempt++ {
			logger.Debugf(ctx, "Starting flash attempt %d/%d", attempt, maxAllowedAttempts)
			bootTimeout := 10 * time.Minute
			// TODO(https://fxbug.dev/493277370): Sorrel and Iris can take longer
			// to flash when USB hubs are busy.
			devType := os.Getenv(botanistconstants.DeviceTypeEnvKey)
			switch devType {
			case "Sorrel":
				bootTimeout = 20 * time.Minute
			case "Iris":
				bootTimeout = 30 * time.Minute
			}
			bootCtx, cancel := context.WithTimeout(ctx, bootTimeout)
			defer cancel()
			// ffx target bootloader boot doesn't work for Sorrel or Iris.
			if t.opts.Netboot && devType != "Sorrel" && devType != "Iris" {
				if err = t.ffx.BootloaderBoot(bootCtx, target, pbPath, tcpFlash); err == nil {
					// If successful, early exit.
					t.usbDiagInFastboot.Store(false)
					break
				}
			} else {
				if err = t.flash(bootCtx, pbPath, target, tcpFlash); err == nil {
					// If successful, early exit.
					t.usbDiagInFastboot.Store(false)
					break
				}
			}
			if attempt == maxAllowedAttempts {
				logger.Errorf(ctx, "Flashing attempt %d/%d failed: %s.", attempt, maxAllowedAttempts, err)
				return err
			} else {
				// If not successful, and we have remaining attempts,
				// try placing the device in fastboot and try again.
				logger.Warningf(ctx, "Flashing attempt %d/%d failed: %s.  Attempting to put device in fastboot.", attempt, maxAllowedAttempts, err)
				err = t.placeInFastboot(ctx)
				if err != nil {
					errWrapped := fmt.Errorf("while placing device back in fastboot: %w", err)
					logger.Errorf(ctx, "%s", errWrapped)
					return errWrapped
				}
			}
		}
	}

	if serialSocketPath != "" {
		connectionTimeout := t.connectionTimeout
		if connectionTimeout == 0 {
			connectionTimeout = 5 * time.Minute
		}
		select {
		case err := <-bootedLogChan:
			return err
		case <-ctx.Done():
			return ctx.Err()
		case <-time.After(connectionTimeout):
			return fmt.Errorf("timed out after %v waiting for device to boot", connectionTimeout)
		}
	}

	return nil
}

// resolveFastbootTransport returns the fastboot target and whether it uses TCP.
func (t *Device) resolveFastbootTransport() (string, bool, error) {
	// TCPFastboot takes precedence over SerialNumber because fastboot over TCP
	// discovers targets over mDNS without exposing a serial number.
	if t.config.TCPFastboot {
		ipv6, err := t.genericFuchsiaTarget.IPv6()
		if err != nil {
			return "", false, err
		}
		if ipv6 == nil || len(ipv6.IP) == 0 {
			return "", false, fmt.Errorf("no IPv6 address resolved for TCP fastboot target %s", t.Nodename())
		}
		return ipv6.String(), true, nil
	}
	if t.config.SerialNumber == "" {
		return "", false, fmt.Errorf("missing serial number for USB fastboot target %s", t.Nodename())
	}
	return "id:" + t.config.SerialNumber, false, nil
}

func (t *Device) flash(ctx context.Context, productBundle, target string, tcpFlash bool) error {
	// Print logs to avoid hitting the I/O timeout.
	ticker := time.NewTicker(2 * time.Minute)
	defer ticker.Stop()
	go func() {
		for range ticker.C {
			logger.Debugf(ctx, "still flashing...")
		}
	}()

	// TODO(https://fxbug.dev/42168777): Need support for ffx target flash for cuckoo tests.
	return t.ffx.Flash(ctx, target, "", productBundle, tcpFlash, t.config.SkipFlashPartitions)
}

type dmcHealthCheckResult struct {
	Nodename      string `json:"nodename"`
	State         string `json:"state"`
	StatusMessage string `json:"status_message"`
	DMSState      string `json:"dms_state"`
}

func checkDMCHealthCheckOutput(out []byte) error {
	trimmed := bytes.TrimSpace(out)
	if len(trimmed) == 0 {
		return errors.New("dmc health-check produced empty output")
	}
	var results []dmcHealthCheckResult
	if err := json.Unmarshal(trimmed, &results); err != nil {
		return fmt.Errorf("failed to parse dmc health-check output %q: %w", string(trimmed), err)
	}
	if len(results) == 0 {
		return errors.New("dmc health-check returned empty results")
	}
	for _, r := range results {
		if r.State != "healthy" {
			return fmt.Errorf("dmc health-check reported node %q state %q (status_message=%q, dms_state=%q)", r.Nodename, r.State, r.StatusMessage, r.DMSState)
		}
	}
	return nil
}

// fastbootRetryBackoff is the backoff duration between dmc recovery attempts.
var fastbootRetryBackoff = time.Second

// dmcUsbDiagTimeout bounds `dmc usb-diag` subprocess execution. It must exceed
// dmc's 19s RPC deadline (`-timeout 5` + 14s host probe budget) while leaving
// headroom inside Swarming's <30s cleanup grace period.
var dmcUsbDiagTimeout = 20 * time.Second

// RunDMCUsbDiag runs `dmc usb-diag -nodename <nodename> -timeout 5` for
// non-emulator targets when DMC_PATH is set, logging output and ignoring
// errors.
func RunDMCUsbDiag(ctx context.Context, nodename string) {
	dmcPath := os.Getenv(testrunnerconstants.DMCPathEnvKey)
	if dmcPath == "" || nodename == "" || nodename == DefaultEmulatorNodename {
		return
	}
	diagCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), dmcUsbDiagTimeout)
	defer cancel()

	var stdoutBuf, stderrBuf bytes.Buffer
	runner := subprocess.Runner{}
	cmd := []string{
		dmcPath,
		"usb-diag",
		"-nodename",
		nodename,
		"-timeout",
		"5",
	}
	err := runner.Run(diagCtx, cmd, subprocess.RunOptions{
		Stdout:  &stdoutBuf,
		Stderr:  &stderrBuf,
		Setpgid: true,
	})
	if stdout := strings.TrimSpace(stdoutBuf.String()); stdout != "" {
		logger.Infof(diagCtx, "dmc usb-diag stdout:\n%s", stdout)
	}
	if stderr := strings.TrimSpace(stderrBuf.String()); stderr != "" {
		logger.Warningf(diagCtx, "dmc usb-diag stderr:\n%s", stderr)
	}
	if err != nil {
		logger.Warningf(diagCtx, "dmc usb-diag failed: %s", err)
	}
}

// ConsumeFastbootUSBDiag reports whether placeInFastboot already ran
// `dmc usb-diag` during this start attempt, and resets the flag.
func (t *Device) ConsumeFastbootUSBDiag() bool {
	return t.usbDiagInFastboot.Swap(false)
}

// placeInFastboot runs the dmc health-check command which attempts to recover
// the device by placing it in fastboot.
func (t *Device) placeInFastboot(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if os.Getenv(testrunnerconstants.DMCPathEnvKey) != "" && t.Nodename() != "" && t.Nodename() != DefaultEmulatorNodename {
		RunDMCUsbDiag(ctx, t.Nodename())
		t.usbDiagInFastboot.Store(true)
	}
	return PlaceInFastboot(ctx, t.Nodename())
}

// PlaceInFastboot resets DMS cached state and runs `dmc health-check` to
// recover the target device into fastboot mode.
func PlaceInFastboot(ctx context.Context, nodename string) error {
	dmcPath := os.Getenv(testrunnerconstants.DMCPathEnvKey)
	if dmcPath == "" {
		return fmt.Errorf("DMC_PATH environment variable is not set")
	}
	runner := subprocess.Runner{}
	resetCmdline := []string{
		dmcPath,
		"reset-devices",
		nodename,
	}
	// dmc health-check always outputs a JSON array to stdout by default.
	cmdline := []string{
		dmcPath,
		"health-check",
		nodename,
	}
	// Run the dmc invocation and wait for the subprocess call to complete.
	// This usually takes ~20 seconds.
	return retry.Retry(ctx, retry.WithMaxAttempts(retry.NewConstantBackoff(fastbootRetryBackoff), 3), func() error {
		// First reset the cached device state in DMS so health-check does not assume
		// the target is already healthy without performing physical recovery.
		if err := runner.Run(ctx, resetCmdline, subprocess.RunOptions{Setpgid: true}); err != nil {
			logger.Warningf(ctx, "dmc reset-devices failed: %s; proceeding to health-check", err)
		}
		var stdoutBuf, stderrBuf bytes.Buffer
		if err := runner.Run(ctx, cmdline, subprocess.RunOptions{
			Stdout:  &stdoutBuf,
			Stderr:  &stderrBuf,
			Setpgid: true,
		}); err != nil {
			return fmt.Errorf("dmc health-check failed: %w (stdout: %q, stderr: %q)", err, stdoutBuf.String(), stderrBuf.String())
		}
		return checkDMCHealthCheckOutput(stdoutBuf.Bytes())
	}, nil)
}

// Stop stops the device.
func (t *Device) Stop() error {
	t.genericFuchsiaTarget.Stop()
	atomic.StoreUint32(&t.stopping, 1)
	return nil
}

// Wait waits for the device target to stop.
func (t *Device) Wait(context.Context) error {
	return ErrUnimplemented
}

// Config returns fields describing the target.
func (t *Device) TestConfig(expectsSSH bool) (any, error) {
	return TestbedConfig(t, expectsSSH, &testbedConfigOptions{PDU: t.config.PDU, Monsoon: t.config.Monsoon})
}

func parseOutSigners(keyPaths []string) ([]ssh.Signer, error) {
	if len(keyPaths) == 0 {
		return nil, errors.New("must supply SSH keys in the config")
	}
	var keys [][]byte
	for _, keyPath := range keyPaths {
		p, err := os.ReadFile(keyPath)
		if err != nil {
			return nil, fmt.Errorf("could not read SSH key file %q: %w", keyPath, err)
		}
		keys = append(keys, p)
	}

	var signers []ssh.Signer
	for _, p := range keys {
		signer, err := ssh.ParsePrivateKey(p)
		if err != nil {
			return nil, err
		}
		signers = append(signers, signer)
	}
	return signers, nil
}
