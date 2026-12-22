// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package targets

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/rsa"
	"crypto/sha256"
	"crypto/x509"
	"encoding/hex"
	"encoding/json"
	"encoding/pem"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"os/user"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/lib/iomisc"
	"go.fuchsia.dev/fuchsia/tools/lib/jsonutil"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
	"go.fuchsia.dev/fuchsia/tools/lib/productbundle"
	"go.fuchsia.dev/fuchsia/tools/lib/retry"
	"go.fuchsia.dev/fuchsia/tools/lib/serial"
	serialconstants "go.fuchsia.dev/fuchsia/tools/lib/serial/constants"
	"go.fuchsia.dev/fuchsia/tools/net/sshutil"

	"golang.org/x/crypto/ssh"
)

const (
	gcemClientBinary = "./gcem_client"

	defaultCreateInstanceTimeout = 10 * time.Minute
	defaultInitTargetTimeout     = 18 * time.Minute
	defaultSerialConnectTimeout  = 3 * time.Minute
	defaultSerialDialTimeout     = 30 * time.Second
	defaultSerialBootTimeout     = 2 * time.Minute
	defaultSerialReadTimeout     = 30 * time.Second
	defaultSerialRetryDelay      = 5 * time.Second
	defaultResolveIPTimeout      = 1 * time.Minute
	maxCreateInstanceAttempts    = 3

	serialTermReadyMarker   = "TERM_IS_dumb"
	serialDataMountedMarker = "DATA_MOUNTED /data"
	sshKeyProvisionedMarker = "SSH_KEY_PROVISIONED"

	// Stage-1 GCE netboot fetcher serial markers emitted by
	// //src/developer/gce-netboot-fetcher.
	stage1HandoffPrefix = "[gce-netboot] HANDOFF "
	stage1ErrorPrefix   = "[gce-netboot] ERROR:"

	// Artifact bounds matching //src/developer/gce-netboot-fetcher/src/metadata.rs.
	maxStaticBootZBIBytes     int64 = 256 * 1024 * 1024
	maxStaticBootVBMetaBytes  int64 = 1024 * 1024
	maxStaticBootStorageBytes int64 = 11 * 1024 * 1024 * 1024

	staticBootPathTokenBytes = 32 // 64 lowercase hex characters
	staticBootNonceBytes     = 8  // 16 lowercase hex characters
)

var androidSparseMagic = []byte{0x3a, 0xff, 0x26, 0xed}

// gceSerial is a ReadWriteCloser that talks to a GCE serial port via SSH.
type gceSerial struct {
	mu      sync.Mutex
	writeMu sync.Mutex
	in      io.WriteCloser
	out     io.Reader
	sess    *ssh.Session
	client  *ssh.Client
	closed  bool
}

func newGCESerial(pkeyPath, username, endpoint string) (*gceSerial, error) {
	return newGCESerialWithTimeout(pkeyPath, username, endpoint, defaultSerialDialTimeout)
}

func newGCESerialWithTimeout(pkeyPath, username, endpoint string, timeout time.Duration) (*gceSerial, error) {
	// Load the pkey and use it to dial the GCE serial port.
	data, err := os.ReadFile(pkeyPath)
	if err != nil {
		return nil, err
	}
	signer, err := ssh.ParsePrivateKey(data)
	if err != nil {
		return nil, err
	}
	sshConfig := &ssh.ClientConfig{
		User: username,
		Auth: []ssh.AuthMethod{
			ssh.PublicKeys(signer),
		},
		// TODO(rudymathu): Replace this with google ssh serial port key.
		HostKeyCallback: ssh.InsecureIgnoreHostKey(),
		Timeout:         timeout,
	}
	conn, err := net.DialTimeout("tcp", endpoint, timeout)
	if err != nil {
		return nil, err
	}
	if timeout > 0 {
		if err := conn.SetDeadline(time.Now().Add(timeout)); err != nil {
			_ = conn.Close()
			return nil, err
		}
	}
	sshConn, chans, reqs, err := ssh.NewClientConn(conn, endpoint, sshConfig)
	if err != nil {
		_ = conn.Close()
		return nil, err
	}
	client := ssh.NewClient(sshConn, chans, reqs)

	// Create an SSH shell and wire up stdio.
	session, err := client.NewSession()
	if err != nil {
		_ = client.Close()
		return nil, err
	}
	out, err := session.StdoutPipe()
	if err != nil {
		_ = session.Close()
		_ = client.Close()
		return nil, err
	}
	in, err := session.StdinPipe()
	if err != nil {
		_ = session.Close()
		_ = client.Close()
		return nil, err
	}
	if err := session.Shell(); err != nil {
		_ = session.Close()
		_ = client.Close()
		return nil, err
	}
	if timeout > 0 {
		// Clear the connection deadline now that the TCP connection, SSH
		// handshake, and serial shell session are established, so subsequent
		// serial reads and writes during the test run do not time out.
		if err := conn.SetDeadline(time.Time{}); err != nil {
			_ = session.Close()
			_ = client.Close()
			return nil, err
		}
	}
	return &gceSerial{
		in:     in,
		out:    out,
		sess:   session,
		client: client,
	}, nil
}

func (s *gceSerial) Read(b []byte) (int, error) {
	s.mu.Lock()
	closed := s.closed
	s.mu.Unlock()
	if closed {
		return 0, os.ErrClosed
	}
	return s.out.Read(b)
}

func (s *gceSerial) Write(b []byte) (int, error) {
	s.mu.Lock()
	closed := s.closed
	s.mu.Unlock()
	if closed {
		return 0, os.ErrClosed
	}
	s.writeMu.Lock()
	defer s.writeMu.Unlock()
	// Chunk out writes to 128 bytes or less. SSH connections to GCE do not
	// seem to properly handle longer messages.
	maxChunkSize := 128
	numChunks := len(b) / maxChunkSize
	if len(b)%maxChunkSize != 0 {
		numChunks++
	}
	bytesWritten := 0
	for i := 0; i < numChunks; i++ {
		start := i * maxChunkSize
		end := min(start+maxChunkSize, len(b))
		n, err := s.in.Write(b[start:end])
		bytesWritten += n
		if err != nil {
			return bytesWritten, err
		}
		time.Sleep(100 * time.Millisecond)
	}
	return bytesWritten, nil
}

func (s *gceSerial) Close() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed {
		return nil
	}
	s.closed = true
	multierr := ""
	if err := s.in.Close(); err != nil {
		multierr += fmt.Sprintf("failed to close serial SSH session input pipe: %s, ", err)
	}
	if err := s.sess.Close(); err != nil {
		multierr += fmt.Sprintf("failed to close serial SSH session: %s, ", err)
	}
	if err := s.client.Close(); err != nil {
		multierr += fmt.Sprintf("failed to close serial SSH client: %s", err)
	}
	if multierr != "" {
		return errors.New(multierr)
	}
	return nil
}

// GCEConfig represents the on disk config used by botanist to launch a GCE
// instance.
type GCEConfig struct {
	// MediatorURL is the url of the GCE Mediator.
	MediatorURL string `json:"mediator_url"`
	// BuildID is the swarming task ID of the associated build.
	BuildID string `json:"build_id"`
	// StaticLoaderImage is the logical static bootloader image key in
	// gce_mediator. When non-empty, botanist boots a pre-created static loader
	// VM and serves Stage-2 product bundle artifacts over an ephemeral VPC HTTP
	// boot server.
	StaticLoaderImage string `json:"static_loader_image,omitempty"`
	// BootHTTPPort is the TCP port for the ephemeral VPC HTTP boot server.
	// Defaults to 0 (ephemeral OS-assigned port) so it never collides with
	// PackageServer (:8083).
	BootHTTPPort int `json:"boot_http_port,omitempty"`
	// CloudProject is the cloud project to create the GCE Instance in.
	CloudProject string `json:"cloud_project"`
	// SwarmingServer is the URL to the swarming server that fed us this
	// task.
	SwarmingServer string `json:"swarming_server"`
	// MachineShape is the shape of the instance we want to create.
	MachineShape string `json:"machine_shape"`
}

// GCE represents a GCE VM running Fuchsia.
type GCE struct {
	*genericFuchsiaTarget
	config                GCEConfig
	currentUser           string
	instanceName          string
	zone                  string
	ipv4                  net.IP
	loggerCtx             context.Context
	opts                  Options
	serial                io.ReadWriteCloser
	createInstanceTimeout time.Duration
	initTargetTimeout     time.Duration
	serialConnectTimeout  time.Duration
	resolveIPTimeout      time.Duration
	// serialConnectBackoff overrides the default backoff used when retrying
	// serial connection, GCE instance creation, and IPv4 resolution.
	serialConnectBackoff retry.Backoff
	// imageNotReadyBackoff overrides the default short backoff used when
	// retrying GCE instance creation after image-not-ready errors. When nil,
	// serialConnectBackoff is used if set.
	imageNotReadyBackoff retry.Backoff
	serialBootTimeout    time.Duration
	serialReadTimeout    time.Duration
	serialRetryDelay     time.Duration
	createdMachineShape  string
	execCommand          func(ctx context.Context, name string, args ...string) *exec.Cmd
	createInstanceFn     func() error
	connectToSerialFn    func() error
	resolveIPv4Fn        func() error
	localVPCIPv4Fn       func() (net.IP, error)
	staticBootCache      *staticBootArtifacts
	bootHTTPMu           sync.Mutex
	bootHTTPServer       *http.Server
	bootHTTPListener     net.Listener
	bootHTTPPort         int
	bootNonce            string
}

var _ FuchsiaTarget = (*GCE)(nil)

// createInstanceRes is returned by the gcem_client's create-instance
// subcommand. Its schema is determined by the CreateInstanceRes proto
// message in http://google3/turquoise/infra/gce_mediator/proto/mediator.proto.
type createInstanceRes struct {
	InstanceName string `json:"instanceName"`
	Zone         string `json:"zone"`
	MachineShape string `json:"machineShape"`
}

// NewGCE creates, starts, and connects to the serial console of a GCE VM.
func NewGCE(ctx context.Context, config GCEConfig, opts Options) (*GCE, error) {
	u, err := user.Current()
	if err != nil {
		return nil, err
	}
	g := &GCE{
		config:      config,
		currentUser: u.Username,
		loggerCtx:   ctx,
		opts:        opts,
	}
	if g.usesStaticLoader() {
		if err := g.validateStaticLoaderConfig(); err != nil {
			return nil, err
		}
	}

	if err := g.initTarget(ctx); err != nil {
		return nil, err
	}

	base, err := newGenericFuchsia(ctx, g.Nodename(), "", []string{g.opts.SSHKey}, g.serial)
	if err != nil {
		return nil, err
	}
	g.genericFuchsiaTarget = base
	return g, nil
}

func defaultExponentialBackoff() retry.Backoff {
	return retry.NewExponentialBackoff(15*time.Second, 30*time.Second, 2)
}

func defaultSerialConnectBackoff() retry.Backoff {
	return retry.NewExponentialBackoff(time.Second, 5*time.Second, 2)
}

func defaultImageNotReadyBackoff() retry.Backoff {
	return retry.NewExponentialBackoff(2*time.Second, 5*time.Second, 1.5)
}

// createInstanceBackoff selects between imageNotReady and defaultBackoff based
// on the most recent createInstance error. Both backoffs keep independent state
// so image-not-ready polls do not advance exponential backoff for subsequent
// stockouts or other transient errors.
type createInstanceBackoff struct {
	defaultBackoff   retry.Backoff
	imageNotReady    retry.Backoff
	useImageNotReady bool
}

func (b *createInstanceBackoff) Reset() {
	b.useImageNotReady = false
	b.defaultBackoff.Reset()
	if b.imageNotReady != nil {
		b.imageNotReady.Reset()
	}
}

func (b *createInstanceBackoff) Next() time.Duration {
	if b.useImageNotReady && b.imageNotReady != nil {
		return b.imageNotReady.Next()
	}
	return b.defaultBackoff.Next()
}

func (g *GCE) newCreateInstanceBackoff() *createInstanceBackoff {
	defaultBackoff := g.serialConnectBackoff
	if defaultBackoff == nil {
		defaultBackoff = defaultExponentialBackoff()
	}
	imageNotReady := g.imageNotReadyBackoff
	if imageNotReady == nil && g.serialConnectBackoff == nil {
		imageNotReady = defaultImageNotReadyBackoff()
	}
	return &createInstanceBackoff{
		defaultBackoff: defaultBackoff,
		imageNotReady:  imageNotReady,
	}
}

func (g *GCE) initTarget(ctx context.Context) (retErr error) {
	defer func() {
		if retErr != nil {
			g.closeBootHTTPServer()
		}
	}()
	connectFn := g.connectToSerialFn
	if connectFn == nil {
		connectFn = g.connectToSerial
	}
	resolveIPFn := g.resolveIPv4Fn
	if resolveIPFn == nil {
		resolveIPFn = g.resolveIPv4
	}
	createInstanceTimeout := g.createInstanceTimeout
	if createInstanceTimeout <= 0 {
		createInstanceTimeout = defaultCreateInstanceTimeout
	}
	initTargetTimeout := g.initTargetTimeout
	if initTargetTimeout <= 0 {
		initTargetTimeout = defaultInitTargetTimeout
	}
	connectTimeout := g.serialConnectTimeout
	if connectTimeout <= 0 {
		connectTimeout = defaultSerialConnectTimeout
	}
	resolveIPTimeout := g.resolveIPTimeout
	if resolveIPTimeout <= 0 {
		resolveIPTimeout = defaultResolveIPTimeout
	}
	// Bound each retry phase exclusively with context.WithTimeout rather than
	// pairing it with retry.WithMaxDuration of the same duration; otherwise
	// WithMaxDuration can stop microseconds before the context timer fires,
	// leaving ctx.Err() == nil and dropping context.DeadlineExceeded.
	connectSerial := func(serialCtx context.Context) error {
		if err := serialCtx.Err(); err != nil {
			return err
		}
		logger.Infof(ctx, "setting up the serial connection to the GCE instance")
		connectCtx, cancelConnect := context.WithTimeout(serialCtx, connectTimeout)
		defer cancelConnect()
		connectSerialErrs := make(chan error)
		defer close(connectSerialErrs)
		go logErrors(ctx, "connectToSerial()", connectSerialErrs)
		baseBackoff := g.serialConnectBackoff
		if baseBackoff == nil {
			baseBackoff = defaultSerialConnectBackoff()
		}
		if err := retry.Retry(connectCtx, baseBackoff, connectFn, connectSerialErrs); err != nil {
			return wrapContextErr(serialCtx, wrapContextErr(connectCtx, err))
		}
		logger.Infof(ctx, "successfully connected to serial")
		return nil
	}

	resolveIP := func(parentCtx context.Context) error {
		if err := parentCtx.Err(); err != nil {
			return fmt.Errorf("failed to resolve IPv4 for GCE instance %s: %w", g.instanceName, err)
		}
		logger.Infof(ctx, "resolving the IPv4 address of GCE instance %s", g.instanceName)
		resolveCtx, cancelResolve := context.WithTimeout(parentCtx, resolveIPTimeout)
		defer cancelResolve()
		resolveIPErrs := make(chan error)
		defer close(resolveIPErrs)
		go logErrors(ctx, "resolveIPv4()", resolveIPErrs)
		baseBackoff := g.serialConnectBackoff
		if baseBackoff == nil {
			baseBackoff = retry.NewExponentialBackoff(time.Second, 10*time.Second, 2)
		}
		if err := retry.Retry(resolveCtx, baseBackoff, resolveIPFn, resolveIPErrs); err != nil {
			return fmt.Errorf("failed to resolve IPv4 for GCE instance %s: %w", g.instanceName, wrapContextErr(parentCtx, wrapContextErr(resolveCtx, err)))
		}
		logger.Infof(ctx, "resolved IPv4 address %s for GCE instance %s (nodename %s)", g.ipv4, g.instanceName, g.Nodename())
		return nil
	}

	// LINT.IfChange(gce_init_failed)
	// Note: gce_mediator's RPC interface (and gcem_client) does not expose a
	// DeleteInstance method, so botanist cannot directly delete an orphaned VM
	// if serial connection fails. Instead, gce_mediator associates every
	// created instance in Datastore with the Swarming task ID and automatically
	// garbage-collects all instances belonging to the task once it completes.
	initCtx, cancelInit := context.WithTimeout(ctx, initTargetTimeout)
	defer cancelInit()

	var lastErr error
	for attempt := 1; attempt <= maxCreateInstanceAttempts; attempt++ {
		if initCtx.Err() != nil {
			if ctx.Err() != nil {
				if lastErr != nil {
					return fmt.Errorf("failed to connect to GCE instance: %w", wrapContextErr(ctx, lastErr))
				}
				return fmt.Errorf("failed to create GCE instance: %w", ctx.Err())
			}
			if lastErr != nil {
				return fmt.Errorf("failed to create and connect to GCE instance: timed out initializing GCE instance after %s: %w", initTargetTimeout, wrapContextErr(initCtx, lastErr))
			}
			return fmt.Errorf("failed to create GCE instance: timed out initializing GCE instance after %s: %w", initTargetTimeout, initCtx.Err())
		}
		g.instanceName = ""
		g.zone = ""
		g.createdMachineShape = ""
		g.ipv4 = nil
		logger.Infof(ctx, "creating the GCE instance (attempt %d/%d)", attempt, maxCreateInstanceAttempts)
		err := func() error {
			createCtx, cancelCreate := context.WithTimeout(initCtx, createInstanceTimeout)
			defer cancelCreate()
			createFn := g.createInstanceFn
			if createFn == nil {
				createFn = func() error {
					return g.createInstance(createCtx)
				}
			}
			createErrs := make(chan error)
			defer close(createErrs)
			go logErrors(ctx, "createInstance()", createErrs)
			createBackoff := g.newCreateInstanceBackoff()
			return wrapContextErr(createCtx, retry.Retry(createCtx, createBackoff, func() error {
				err := createFn()
				createBackoff.useImageNotReady = isImageNotReadyCreateInstanceError(err)
				return err
			}, createErrs))
		}()
		if err != nil {
			if ctx.Err() != nil {
				return fmt.Errorf("failed to create GCE instance: %w", wrapContextErr(ctx, err))
			}
			if initCtx.Err() != nil {
				return fmt.Errorf("failed to create GCE instance: timed out initializing GCE instance after %s: %w", initTargetTimeout, wrapContextErr(initCtx, err))
			}
			// Return immediately rather than repeating the createInstanceTimeout
			// createInstance backoff loop maxCreateInstanceAttempts times;
			// the outer loop is strictly for recreating a VM whose serial
			// console failed to become reachable after creation succeeded.
			return fmt.Errorf("failed to create GCE instance: %w", err)
		}
		if g.createdMachineShape != "" {
			logger.Infof(ctx, "successfully created GCE instance: Name: %s, Zone: %s, Shape: %s", g.instanceName, g.zone, g.createdMachineShape)
		} else {
			logger.Infof(ctx, "successfully created GCE instance: Name: %s, Zone: %s", g.instanceName, g.zone)
		}
		if err := connectSerial(initCtx); err != nil {
			lastErr = err
			if ctx.Err() != nil {
				return fmt.Errorf("failed to connect to GCE instance: %w", wrapContextErr(ctx, err))
			}
			if initCtx.Err() != nil {
				return fmt.Errorf("failed to create and connect to GCE instance: timed out initializing GCE instance after %s: %w", initTargetTimeout, wrapContextErr(initCtx, lastErr))
			}
			if attempt == maxCreateInstanceAttempts {
				break
			}
			logger.Warningf(ctx, "failed to connect to serial for GCE instance %s in %s (%s); recreating instance", g.instanceName, g.zone, err)
			continue
		}
		return resolveIP(initCtx)
	}
	return fmt.Errorf("failed to create and connect to GCE instance after %d attempts: %w", maxCreateInstanceAttempts, lastErr)
	// LINT.ThenChange(//tools/testing/tefmocheck/check-configs.yaml:gce_init_failed)
}

func logErrors(ctx context.Context, functionName string, errs <-chan error) {
	for {
		err, more := <-errs
		if err != nil {
			logger.Errorf(ctx, "%s failed: %s, retrying", functionName, err)
		}
		if !more {
			return
		}
	}
}

// serialTimeouts returns the effective serial console boot timeout, per-read IO
// timeout, and retry delay, falling back to connectionTimeout or the package
// defaults when unset on g.
func (g *GCE) serialTimeouts() (bootTimeout, readTimeout, retryDelay time.Duration) {
	bootTimeout = g.serialBootTimeout
	if bootTimeout <= 0 {
		if g.connectionTimeout > 0 {
			bootTimeout = g.connectionTimeout
		} else {
			bootTimeout = defaultSerialBootTimeout
		}
	}
	readTimeout = g.serialReadTimeout
	if readTimeout <= 0 {
		readTimeout = defaultSerialReadTimeout
	}
	retryDelay = g.serialRetryDelay
	if retryDelay <= 0 {
		retryDelay = defaultSerialRetryDelay
	}
	return bootTimeout, readTimeout, retryDelay
}

// waitForSerialReady starts the local serial server (if not already started)
// and waits up to bootTimeout for the GCE serial console to emit a shell
// cursor ("$ "), returning the connected SerialSocket.
func (g *GCE) waitForSerialReady(ctx context.Context, bootTimeout, readTimeout, retryDelay time.Duration) (*serial.SerialSocket, error) {
	if g.serial == nil {
		return nil, fmt.Errorf("serial is not connected")
	}
	if err := g.StartSerialServer(); err != nil {
		return nil, err
	}

	logger.Infof(g.loggerCtx, "waiting for GCE serial console to be ready")
	bootCtx, cancel := context.WithTimeout(ctx, bootTimeout)
	defer cancel()
	var socket *serial.SerialSocket
	bootBackoff := retry.WithMaxDuration(retry.NewConstantBackoff(retryDelay), bootTimeout)
	if err := retry.Retry(bootCtx, bootBackoff, func() error {
		var err error
		socket, err = serial.NewSocketWithIOTimeout(bootCtx, g.SerialSocketPath(), readTimeout, true)
		return err
	}, nil); err != nil {
		return nil, err
	}
	return socket, nil
}

// runSerialCommandWithRetry sends cmd over *socket and waits up to readTimeout
// for expected to appear in serial output, retrying up to maxAttempts times on
// error or timeout. On a failed attempt, *socket is closed so the next attempt
// opens a fresh connection; on success, *socket remains open for reuse.
func (g *GCE) runSerialCommandWithRetry(
	ctx context.Context,
	socket **serial.SerialSocket,
	cmd []string,
	expected string,
	readTimeout, retryDelay time.Duration,
	maxAttempts uint64,
	timeoutWarning string,
) error {
	retryBackoff := retry.WithMaxAttempts(retry.NewConstantBackoff(retryDelay), maxAttempts)
	return retry.Retry(ctx, retryBackoff, func() error {
		if *socket == nil {
			s, err := serial.NewSocketWithIOTimeout(ctx, g.SerialSocketPath(), readTimeout, false)
			if err != nil {
				return err
			}
			*socket = s
		}
		if err := serial.RunCommands(ctx, *socket, []serial.Command{{Cmd: cmd}}); err != nil {
			(*socket).Close()
			*socket = nil
			return err
		}
		truncCtx, cancel := context.WithTimeout(ctx, readTimeout)
		_, readErr := iomisc.ReadUntilMatchString(truncCtx, *socket, expected)
		cancel()
		if readErr != nil {
			if errors.Is(readErr, truncCtx.Err()) || errors.Is(readErr, os.ErrDeadlineExceeded) {
				logger.Warningf(ctx, "%s", timeoutWarning)
			} else {
				logger.Errorf(ctx, "unexpected error checking serial output for %q: %s", expected, readErr)
			}
			(*socket).Close()
			*socket = nil
		}
		return readErr
	}, nil)
}

func (g *GCE) readAuthorizedPubkey() (string, error) {
	p, err := os.ReadFile(g.opts.AuthorizedKey)
	if err != nil {
		return "", err
	}
	var pubkey string
	if parsedKey, _, _, _, err := ssh.ParseAuthorizedKey(p); err == nil {
		pubkey = strings.TrimSpace(string(ssh.MarshalAuthorizedKey(parsedKey)))
	} else {
		pubkey = strings.TrimSpace(string(p))
	}
	return fmt.Sprintf("%s %s", pubkey, g.currentUser), nil
}

// Provisions an SSH key over the serial connection.
func (g *GCE) provisionSSHKey(ctx context.Context) error {
	if g.serial == nil {
		return fmt.Errorf("serial is not connected")
	}
	if err := g.StartSerialServer(); err != nil {
		return err
	}
	pubkey, err := g.readAuthorizedPubkey()
	if err != nil {
		return err
	}

	bootTimeout, readTimeout, retryDelay := g.serialTimeouts()
	socket, err := g.waitForSerialReady(ctx, bootTimeout, readTimeout, retryDelay)
	if err != nil {
		return err
	}
	return g.provisionSSHKeyWithSocket(ctx, socket, pubkey, readTimeout, retryDelay)
}

func (g *GCE) provisionSSHKeyWithSocket(ctx context.Context, socket *serial.SerialSocket, pubkey string, readTimeout, retryDelay time.Duration) error {
	defer func() {
		if socket != nil {
			socket.Close()
		}
	}()

	if pubkey == "" {
		var err error
		pubkey, err = g.readAuthorizedPubkey()
		if err != nil {
			return err
		}
	}

	logger.Infof(g.loggerCtx, "disabling serial echo (TERM=dumb)")
	// Switch zxsh (sh:console) from UartEcho (TERM=uart) to PromptOnly
	// (TERM=dumb) so the shell does not echo subsequent commands
	// character-by-character through the kernel serial lock or overflow
	// console.cm's 255-byte input FIFO. Validate via "$TERM" expansion so
	// echoed command text cannot false-match before export takes effect.
	termCmd := []string{"export", "TERM=dumb", "&&", "echo", "TERM_IS_$TERM"}
	if err := g.runSerialCommandWithRetry(
		ctx,
		&socket,
		termCmd,
		serialTermReadyMarker,
		readTimeout,
		retryDelay,
		3,
		"timed out waiting for TERM=dumb confirmation over serial",
	); err != nil {
		return fmt.Errorf("failed to set TERM=dumb over serial: %w", err)
	}

	logger.Infof(g.loggerCtx, "waiting for /data to be mounted over serial")
	// Wait for console-launcher/fshost to mount /data in a bounded loop
	// (up to 15s per attempt) before writing /data/ssh/authorized_keys, so
	// storage mount failures surface distinctly from SSH key corruption.
	dataWaitCmd := []string{
		"d=/data;", "i=0;",
		"while", "!", "[", "-d", "\"$d\"", "]", "&&", "[", "$i", "-lt", "150", "];", "do", "msleep", "100;", "i=$((i+1));", "done;",
		"[", "-d", "\"$d\"", "]", "&&", "echo", "\"DATA_MOUNTED $d\"",
	}
	if err := g.runSerialCommandWithRetry(
		ctx,
		&socket,
		dataWaitCmd,
		serialDataMountedMarker,
		readTimeout,
		retryDelay,
		3,
		"timed out waiting for /data to be mounted over serial",
	); err != nil {
		return fmt.Errorf("failed waiting for /data to be mounted over serial: %w", err)
	}

	logger.Infof(g.loggerCtx, "provisioning SSH key over serial")
	expected := fmt.Sprintf("%s %s", sshKeyProvisionedMarker, pubkey)
	provisionCmd := []string{
		"mkdir", "-p", "/data/ssh",
		"&&", "echo", fmt.Sprintf("%q", pubkey), ">", "/data/ssh/authorized_keys",
		"&&", "read", "-r", "line", "<", "/data/ssh/authorized_keys",
		"&&", "echo", fmt.Sprintf("\"%s $line\"", sshKeyProvisionedMarker),
	}
	if err := g.runSerialCommandWithRetry(
		ctx,
		&socket,
		provisionCmd,
		expected,
		readTimeout,
		retryDelay,
		5,
		"ssh key is corrupted",
	); err != nil {
		return fmt.Errorf("failed to provision SSH key over serial: %w", err)
	}
	logger.Infof(g.loggerCtx, "successfully provisioned SSH key")
	return nil
}

func getSerialEndpoint(zone string) string {
	zoneParts := strings.Split(zone, "-")
	region := strings.ToLower(strings.Join(zoneParts[:len(zoneParts)-1], "-"))
	return fmt.Sprintf("%s-ssh-serialport.googleapis.com:9600", region)
}

func (g *GCE) connectToSerial() error {
	username := fmt.Sprintf(
		"%s.%s.%s.%s.%s",
		g.config.CloudProject,
		g.zone,
		g.instanceName,
		g.currentUser,
		"replay-from=0",
	)
	serial, err := newGCESerial(g.opts.SSHKey, username, getSerialEndpoint(g.zone))
	g.serial = serial
	return err
}

func (g *GCE) commandContext(ctx context.Context, name string, args ...string) *exec.Cmd {
	if g.execCommand != nil {
		return g.execCommand(ctx, name, args...)
	}
	return exec.CommandContext(ctx, name, args...)
}

func wrapContextErr(ctx context.Context, err error) error {
	if err == nil {
		return nil
	}
	if ctxErr := ctx.Err(); ctxErr != nil && !errors.Is(err, ctxErr) {
		return fmt.Errorf("%w: %w", ctxErr, err)
	}
	return err
}

// isPermanentCreateInstanceError reports whether stderr from gcem_client
// create-instance indicates a terminal failure that cannot succeed on retry.
func isPermanentCreateInstanceError(stderr string) bool {
	for _, substr := range []string{
		"code = InvalidArgument",
		"code = ResourceExhausted",
		"code = PermissionDenied",
		"code = Unauthenticated",
		"is in terminal status FAILED",
		"is in terminal status DELETING",
		"failed to read pubkey file",
		"failed to parse public key",
		"-machine-shape cannot be empty",
		"-static-loader-image",
		"-boot-metadata",
		"invalid fuchsia-boot",
		"invalid boot_metadata",
	} {
		if strings.Contains(stderr, substr) {
			return true
		}
	}
	return false
}

// isImageNotReadyCreateInstanceError reports whether err from createInstance
// indicates the source GCE image is still being created and should be polled
// with a shorter backoff than stockouts or other transient errors.
func isImageNotReadyCreateInstanceError(err error) bool {
	if err == nil {
		return false
	}
	msg := err.Error()
	for _, substr := range []string{
		"is not ready yet (status: PENDING)",
		"NOT_FOUND (Creating in Datastore)",
	} {
		if strings.Contains(msg, substr) {
			return true
		}
	}
	return false
}

func (g *GCE) staticLoaderImage() string {
	return strings.TrimSpace(g.config.StaticLoaderImage)
}

func (g *GCE) usesStaticLoader() bool {
	return g.staticLoaderImage() != ""
}

type fuchsiaBootArtifact struct {
	URL    string `json:"url"`
	SHA256 string `json:"sha256"`
	Size   int64  `json:"size"`
}

type fuchsiaBootStorage struct {
	Partition string `json:"partition"`
	Format    string `json:"format"`
	URL       string `json:"url"`
	SHA256    string `json:"sha256"`
	Size      int64  `json:"size"`
}

type fuchsiaBootManifest struct {
	Version   int                  `json:"version"`
	Mode      string               `json:"mode"`
	ZBI       fuchsiaBootArtifact  `json:"zbi"`
	VBMeta    *fuchsiaBootArtifact `json:"vbmeta,omitempty"`
	Storage   *fuchsiaBootStorage  `json:"storage,omitempty"`
	BootNonce string               `json:"boot_nonce"`
}

type resolvedArtifact struct {
	path   string
	sha256 string
	size   int64
}

type staticBootArtifacts struct {
	bundlesPath string
	bundleName  string
	zbi         resolvedArtifact
	vbmeta      *resolvedArtifact
	storage     *resolvedArtifact
}

func (g *GCE) validateStaticLoaderConfig() error {
	if g.config.BuildID != "" {
		return retry.Fatal(errors.New("static_loader_image cannot be combined with non-empty build_id"))
	}
	if g.config.BootHTTPPort < 0 || g.config.BootHTTPPort > 65535 {
		return retry.Fatal(fmt.Errorf("invalid boot_http_port %d: must be in 0..65535", g.config.BootHTTPPort))
	}
	if strings.TrimSpace(g.opts.ProductBundles) == "" {
		return retry.Fatal(errors.New("-product-bundles is required when static_loader_image is set"))
	}
	if strings.TrimSpace(g.opts.ProductBundleName) == "" {
		return retry.Fatal(errors.New("-product-bundle-name is required when static_loader_image is set"))
	}
	return nil
}

func hashAndValidateArtifact(kind, path string, maxBytes int64, requireSparseMagic bool) (resolvedArtifact, error) {
	f, err := os.Open(path)
	if err != nil {
		return resolvedArtifact{}, retry.Fatal(fmt.Errorf("failed to open %s artifact %q: %w", kind, path, err))
	}
	defer f.Close()

	info, err := f.Stat()
	if err != nil {
		return resolvedArtifact{}, retry.Fatal(fmt.Errorf("failed to stat %s artifact %q: %w", kind, path, err))
	}
	if !info.Mode().IsRegular() {
		return resolvedArtifact{}, retry.Fatal(fmt.Errorf("%s artifact %q is not a regular file", kind, path))
	}
	if info.Size() == 0 || info.Size() > maxBytes {
		return resolvedArtifact{}, retry.Fatal(fmt.Errorf("%s artifact %q size %d is outside allowed range 1..%d bytes", kind, path, info.Size(), maxBytes))
	}

	if requireSparseMagic {
		var magic [4]byte
		n, err := io.ReadFull(f, magic[:])
		if err != nil && !errors.Is(err, io.EOF) && !errors.Is(err, io.ErrUnexpectedEOF) {
			return resolvedArtifact{}, retry.Fatal(fmt.Errorf("failed to read %s sparse magic header from %q: %w", kind, path, err))
		}
		if n < len(androidSparseMagic) || !bytes.Equal(magic[:], androidSparseMagic) {
			return resolvedArtifact{}, retry.Fatal(fmt.Errorf("%s artifact %q is not an Android sparse image (expected magic 3a ff 26 ed, got %x)", kind, path, magic[:n]))
		}
		if _, err := f.Seek(0, io.SeekStart); err != nil {
			return resolvedArtifact{}, retry.Fatal(fmt.Errorf("failed to seek %s artifact %q: %w", kind, path, err))
		}
	}

	hasher := sha256.New()
	size, err := io.Copy(hasher, f)
	if err != nil {
		return resolvedArtifact{}, retry.Fatal(fmt.Errorf("failed to hash %s artifact %q: %w", kind, path, err))
	}
	if size == 0 || size > maxBytes {
		return resolvedArtifact{}, retry.Fatal(fmt.Errorf("%s artifact %q size %d is outside allowed range 1..%d bytes", kind, path, size, maxBytes))
	}
	return resolvedArtifact{
		path:   path,
		sha256: hex.EncodeToString(hasher.Sum(nil)),
		size:   size,
	}, nil
}

func (g *GCE) prepareStaticBootArtifacts() (*staticBootArtifacts, error) {
	if err := g.validateStaticLoaderConfig(); err != nil {
		return nil, err
	}

	g.bootHTTPMu.Lock()
	cached := g.staticBootCache
	g.bootHTTPMu.Unlock()
	if cached != nil && cached.bundlesPath == g.opts.ProductBundles && cached.bundleName == g.opts.ProductBundleName {
		return cached, nil
	}

	var productBundles []build.ProductBundle
	if err := jsonutil.ReadFromFile(g.opts.ProductBundles, &productBundles); err != nil {
		return nil, retry.Fatal(fmt.Errorf("failed to read product bundles manifest %q: %w", g.opts.ProductBundles, err))
	}
	pbDir := build.GetPbPathByName(productBundles, g.opts.ProductBundleName)
	if pbDir == "" {
		return nil, retry.Fatal(fmt.Errorf("product bundle %q not found in %q", g.opts.ProductBundleName, g.opts.ProductBundles))
	}
	if !filepath.IsAbs(pbDir) {
		if _, err := os.Stat(filepath.Join(pbDir, "product_bundle.json")); errors.Is(err, os.ErrNotExist) {
			candidate := filepath.Join(filepath.Dir(g.opts.ProductBundles), pbDir)
			if _, candidateErr := os.Stat(filepath.Join(candidate, "product_bundle.json")); candidateErr == nil {
				pbDir = candidate
			}
		}
	}

	pb, err := productbundle.Load(pbDir)
	if err != nil {
		return nil, retry.Fatal(err)
	}

	// Prefer fxfs.fastboot over legacy fxfs-blk in a single pass, matching
	// //tools/integration/testsharder/images.go.
	var zbiPath, vbmetaPath, fxfsFastbootPath, fxfsBlkPath string
	for _, img := range pb.SystemA {
		if img.Path == "" {
			continue
		}
		switch {
		case img.Type == "zbi":
			if zbiPath == "" {
				zbiPath = pb.ImagePath(img)
			}
		case img.Type == "vbmeta":
			if vbmetaPath == "" {
				vbmetaPath = pb.ImagePath(img)
			}
		case img.Type == "blk" && img.Name == "fxfs.fastboot":
			if fxfsFastbootPath == "" {
				fxfsFastbootPath = pb.ImagePath(img)
			}
		case img.Type == "fxfs-blk":
			if fxfsBlkPath == "" {
				fxfsBlkPath = pb.ImagePath(img)
			}
		}
	}
	var storagePath string
	var storageIsFallbackFxfsBlk bool
	if fxfsFastbootPath != "" {
		storagePath = fxfsFastbootPath
	} else if fxfsBlkPath != "" {
		storagePath = fxfsBlkPath
		storageIsFallbackFxfsBlk = true
	}
	if zbiPath == "" {
		return nil, retry.Fatal(fmt.Errorf("product bundle at %q does not contain a system_a ZBI image", pbDir))
	}

	zbi, err := hashAndValidateArtifact("zbi", zbiPath, maxStaticBootZBIBytes, false)
	if err != nil {
		return nil, err
	}
	artifacts := &staticBootArtifacts{
		bundlesPath: g.opts.ProductBundles,
		bundleName:  g.opts.ProductBundleName,
		zbi:         zbi,
	}
	if vbmetaPath != "" {
		vbmeta, err := hashAndValidateArtifact("vbmeta", vbmetaPath, maxStaticBootVBMetaBytes, false)
		if err != nil {
			return nil, err
		}
		artifacts.vbmeta = &vbmeta
	}
	if storagePath != "" {
		storage, err := hashAndValidateArtifact("storage", storagePath, maxStaticBootStorageBytes, storageIsFallbackFxfsBlk)
		if err != nil {
			return nil, err
		}
		artifacts.storage = &storage
	}

	g.bootHTTPMu.Lock()
	g.staticBootCache = artifacts
	g.bootHTTPMu.Unlock()
	return artifacts, nil
}

func isRFC1918IPv4(ip net.IP) (net.IP, bool) {
	ip4 := ip.To4()
	if ip4 == nil || ip4.IsLoopback() || ip4.IsLinkLocalUnicast() || !ip4.IsPrivate() {
		return nil, false
	}
	return ip4, true
}

func selectRFC1918IPv4FromAddrs(addrs []net.Addr) (net.IP, error) {
	for _, addr := range addrs {
		var ip net.IP
		switch v := addr.(type) {
		case *net.IPNet:
			ip = v.IP
		case *net.IPAddr:
			ip = v.IP
		}
		if ip4, ok := isRFC1918IPv4(ip); ok {
			return ip4, nil
		}
	}
	return nil, errors.New("no RFC1918 private IPv4 address found on local interfaces")
}

func probeOutboundVPCIPv4() (net.IP, bool) {
	conn, err := net.Dial("udp4", "169.254.169.254:80")
	if err != nil {
		return nil, false
	}
	defer conn.Close()
	udpAddr, ok := conn.LocalAddr().(*net.UDPAddr)
	if !ok {
		return nil, false
	}
	return isRFC1918IPv4(udpAddr.IP)
}

func discoverLocalVPCIPv4() (net.IP, error) {
	if ip, ok := probeOutboundVPCIPv4(); ok {
		return ip, nil
	}
	addrs, err := net.InterfaceAddrs()
	if err != nil {
		return nil, fmt.Errorf("failed to list local network interface addresses: %w", err)
	}
	return selectRFC1918IPv4FromAddrs(addrs)
}

func (g *GCE) closeBootHTTPServer() {
	g.bootHTTPMu.Lock()
	srv := g.bootHTTPServer
	ln := g.bootHTTPListener
	g.bootHTTPServer = nil
	g.bootHTTPListener = nil
	g.bootHTTPPort = 0
	g.bootHTTPMu.Unlock()
	if srv != nil {
		_ = srv.Close()
	}
	if ln != nil {
		_ = ln.Close()
	}
}

func (g *GCE) startBootHTTPServer(artifacts *staticBootArtifacts) ([]byte, error) {
	discoverIP := g.localVPCIPv4Fn
	if discoverIP == nil {
		discoverIP = discoverLocalVPCIPv4
	}
	localIP, err := discoverIP()
	if err != nil {
		return nil, retry.Fatal(fmt.Errorf("failed to discover local VPC IPv4 address: %w", err))
	}
	ip4, ok := isRFC1918IPv4(localIP)
	if !ok {
		return nil, retry.Fatal(fmt.Errorf("discovered local IP %v is not an RFC1918 private IPv4 address", localIP))
	}

	tokenBytes := make([]byte, staticBootPathTokenBytes)
	if _, err := rand.Read(tokenBytes); err != nil {
		return nil, retry.Fatal(fmt.Errorf("failed to generate boot HTTP path token: %w", err))
	}
	token := hex.EncodeToString(tokenBytes)

	nonceBytes := make([]byte, staticBootNonceBytes)
	if _, err := rand.Read(nonceBytes); err != nil {
		return nil, retry.Fatal(fmt.Errorf("failed to generate boot_nonce: %w", err))
	}
	bootNonce := hex.EncodeToString(nonceBytes)

	routes := map[string]string{
		"/" + token + "/zbi": artifacts.zbi.path,
	}
	if artifacts.vbmeta != nil {
		routes["/"+token+"/vbmeta"] = artifacts.vbmeta.path
	}
	if artifacts.storage != nil {
		routes["/"+token+"/storage"] = artifacts.storage.path
	}

	listenAddr := fmt.Sprintf("0.0.0.0:%d", g.config.BootHTTPPort)
	ln, err := net.Listen("tcp", listenAddr)
	if err != nil {
		return nil, retry.Fatal(fmt.Errorf("failed to listen on boot HTTP address %s: %w", listenAddr, err))
	}
	port := ln.Addr().(*net.TCPAddr).Port

	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet && r.Method != http.MethodHead {
			w.Header().Set("Allow", "GET, HEAD")
			http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
			return
		}
		filePath, allowed := routes[r.URL.Path]
		if !allowed {
			http.NotFound(w, r)
			return
		}
		f, err := os.Open(filePath)
		if err != nil {
			http.Error(w, "artifact unavailable", http.StatusInternalServerError)
			return
		}
		defer f.Close()
		info, err := f.Stat()
		if err != nil {
			http.Error(w, "artifact unavailable", http.StatusInternalServerError)
			return
		}
		w.Header().Set("Content-Type", "application/octet-stream")
		http.ServeContent(w, r, "", info.ModTime(), f)
	})

	srv := &http.Server{
		Handler:           handler,
		ReadHeaderTimeout: 10 * time.Second,
	}

	g.bootHTTPMu.Lock()
	prevSrv := g.bootHTTPServer
	prevLn := g.bootHTTPListener
	g.bootHTTPServer = srv
	g.bootHTTPListener = ln
	g.bootHTTPPort = port
	g.bootNonce = bootNonce
	g.bootHTTPMu.Unlock()
	if prevSrv != nil {
		_ = prevSrv.Close()
	}
	if prevLn != nil {
		_ = prevLn.Close()
	}

	go func() {
		if err := srv.Serve(ln); err != nil && !errors.Is(err, http.ErrServerClosed) {
			logger.Errorf(g.loggerCtx, "boot HTTP server failed: %s", err)
		}
	}()

	baseURL := fmt.Sprintf("http://%s:%d/%s", ip4.String(), port, token)
	manifest := fuchsiaBootManifest{
		Version: 1,
		Mode:    "bringup",
		ZBI: fuchsiaBootArtifact{
			URL:    baseURL + "/zbi",
			SHA256: artifacts.zbi.sha256,
			Size:   artifacts.zbi.size,
		},
		BootNonce: bootNonce,
	}
	if artifacts.vbmeta != nil {
		manifest.VBMeta = &fuchsiaBootArtifact{
			URL:    baseURL + "/vbmeta",
			SHA256: artifacts.vbmeta.sha256,
			Size:   artifacts.vbmeta.size,
		}
	}
	if artifacts.storage != nil {
		manifest.Mode = "core"
		manifest.Storage = &fuchsiaBootStorage{
			Partition: "fvm",
			Format:    "android_sparse",
			URL:       baseURL + "/storage",
			SHA256:    artifacts.storage.sha256,
			Size:      artifacts.storage.size,
		}
	}

	manifestJSON, err := json.Marshal(manifest)
	if err != nil {
		g.closeBootHTTPServer()
		return nil, retry.Fatal(fmt.Errorf("failed to marshal fuchsia-boot metadata: %w", err))
	}

	logger.Infof(
		g.loggerCtx,
		"started static bootloader HTTP server on %s:%d (mode=%s, boot_nonce=%s, zbi=%d bytes, vbmeta=%t, storage=%t)",
		ip4.String(),
		port,
		manifest.Mode,
		bootNonce,
		manifest.ZBI.Size,
		manifest.VBMeta != nil,
		manifest.Storage != nil,
	)
	return manifestJSON, nil
}

func (g *GCE) runCreateInstance(ctx context.Context, invocation []string) error {
	logger.Infof(g.loggerCtx, "GCE Mediator client command: %s", invocation)
	cmd := g.commandContext(ctx, invocation[0], invocation[1:]...)
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = io.MultiWriter(os.Stderr, &stderr)

	if err := cmd.Run(); err != nil {
		ctxCanceled := ctx.Err() != nil
		err = wrapContextErr(ctx, err)
		errMsg := strings.TrimSpace(stderr.String())
		if errMsg != "" {
			err = fmt.Errorf("gcem_client create-instance failed: %w: %s", err, errMsg)
		} else {
			err = fmt.Errorf("gcem_client create-instance failed: %w", err)
		}
		if !ctxCanceled && isPermanentCreateInstanceError(errMsg) {
			return retry.Fatal(err)
		}
		return err
	}

	var res createInstanceRes
	if err := json.Unmarshal(stdout.Bytes(), &res); err != nil {
		return fmt.Errorf("failed to decode gcem_client create-instance output: %w", err)
	}
	g.instanceName = res.InstanceName
	g.zone = res.Zone
	g.createdMachineShape = res.MachineShape
	return nil
}

func (g *GCE) createStaticLoaderInstance(ctx context.Context) (retErr error) {
	g.closeBootHTTPServer()
	artifacts, err := g.prepareStaticBootArtifacts()
	if err != nil {
		return err
	}
	taskID := os.Getenv("SWARMING_TASK_ID")
	if taskID == "" {
		return retry.Fatal(errors.New("task did not specify SWARMING_TASK_ID"))
	}
	manifestJSON, err := g.startBootHTTPServer(artifacts)
	if err != nil {
		return err
	}
	defer func() {
		if retErr != nil {
			g.closeBootHTTPServer()
		}
	}()
	tmpFile, err := os.CreateTemp("", "fuchsia-boot-*.json")
	if err != nil {
		return retry.Fatal(fmt.Errorf("failed to create fuchsia-boot metadata file: %w", err))
	}
	metadataPath := tmpFile.Name()
	defer os.Remove(metadataPath)
	if err := tmpFile.Chmod(0o600); err != nil {
		_ = tmpFile.Close()
		return retry.Fatal(fmt.Errorf("failed to chmod fuchsia-boot metadata file: %w", err))
	}
	if _, err := tmpFile.Write(manifestJSON); err != nil {
		_ = tmpFile.Close()
		return retry.Fatal(fmt.Errorf("failed to write fuchsia-boot metadata file: %w", err))
	}
	if err := tmpFile.Close(); err != nil {
		return retry.Fatal(fmt.Errorf("failed to close fuchsia-boot metadata file: %w", err))
	}

	invocation := []string{
		gcemClientBinary,
		"create-instance",
		"-host", g.config.MediatorURL,
		"-project", g.config.CloudProject,
		"-static-loader-image", g.staticLoaderImage(),
		"-boot-metadata", "fuchsia-boot=@" + metadataPath,
		"-task-id", taskID,
		"-swarming-host", g.config.SwarmingServer,
		"-machine-shape", g.config.MachineShape,
	}
	if g.opts.AuthorizedKey != "" {
		invocation = append(invocation, "-user", g.currentUser, "-pubkey", g.opts.AuthorizedKey)
	}
	return g.runCreateInstance(ctx, invocation)
}

func (g *GCE) createInstance(ctx context.Context) error {
	if g.usesStaticLoader() {
		return g.createStaticLoaderInstance(ctx)
	}

	taskID := os.Getenv("SWARMING_TASK_ID")
	if taskID == "" {
		return retry.Fatal(errors.New("task did not specify SWARMING_TASK_ID"))
	}

	invocation := []string{
		gcemClientBinary,
		"create-instance",
		"-host", g.config.MediatorURL,
		"-project", g.config.CloudProject,
		"-build-id", g.config.BuildID,
		"-task-id", taskID,
		"-swarming-host", g.config.SwarmingServer,
		"-machine-shape", g.config.MachineShape,
		"-user", g.currentUser,
		"-pubkey", g.opts.AuthorizedKey,
	}
	return g.runCreateInstance(ctx, invocation)
}

// generatePrivateKey generates a 2048 bit RSA private key, writes it to
// a temporary file, and returns the path to the key.
func generatePrivateKey() (string, error) {
	pkey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		return "", err
	}
	f, err := os.CreateTemp("", "gce_pkey")
	if err != nil {
		return "", err
	}
	defer f.Close()
	pemBlock := &pem.Block{
		Type:    "RSA PRIVATE KEY",
		Headers: nil,
		Bytes:   x509.MarshalPKCS1PrivateKey(pkey),
	}
	return f.Name(), pem.Encode(f, pemBlock)
}

// generatePublicKey reads the private key at path pkey and generates a public
// key in Authorized Keys format. Returns the path to the public key file.
func generatePublicKey(pkeyFile string) (string, error) {
	if pkeyFile == "" {
		return "", errors.New("no private key file provided")
	}
	data, err := os.ReadFile(pkeyFile)
	if err != nil {
		return "", err
	}
	block, _ := pem.Decode(data)
	pkey, err := x509.ParsePKCS1PrivateKey(block.Bytes)
	if err != nil {
		return "", err
	}
	pubkey, err := ssh.NewPublicKey(pkey.Public())
	if err != nil {
		return "", err
	}
	f, err := os.CreateTemp("", "gce_pubkey")
	if err != nil {
		return "", err
	}
	defer f.Close()
	_, err = f.Write(ssh.MarshalAuthorizedKey(pubkey))
	return f.Name(), err
}

func (g *GCE) resolveIPv4() error {
	if g.instanceName == "" || g.zone == "" || g.config.CloudProject == "" {
		return fmt.Errorf("cannot resolve IPv4 with incomplete GCE config (instance=%q, zone=%q, project=%q)", g.instanceName, g.zone, g.config.CloudProject)
	}
	fqdn := fmt.Sprintf("%s.%s.c.%s.internal", g.instanceName, g.zone, g.config.CloudProject)
	addr, err := net.ResolveIPAddr("ip4", fqdn)
	if err != nil {
		if g.loggerCtx != nil {
			logger.Infof(g.loggerCtx, "failed to resolve IPv4 of instance %s: %s", g.instanceName, err)
		}
		return err
	}
	g.ipv4 = addr.IP
	return nil
}

func (g *GCE) IPv4() (net.IP, error) {
	if g.ipv4 == nil {
		if err := g.resolveIPv4(); err != nil {
			return nil, err
		}
	}
	return g.ipv4, nil
}

// GCE targets don't have IPv6 addresses.
func (g *GCE) IPv6() (*net.IPAddr, error) {
	return nil, nil
}

// Nodename returns the Fuchsia nodename of the GCE instance.
//
// GCE assigns every VM's primary network interface (nic0) a deterministic MAC
// address with the 42:01 locally administered OUI prefix followed by the 4
// octets of its internal IPv4 address (42:01:ip[0]:ip[1]:ip[2]:ip[3]), which
// device-name-provider formats as "fuchsia-4201-XXXX-XXXX".
//
// g.ipv4 is resolved during target initialization (initTarget), so Nodename
// reads the cached IPv4 address without performing network lookups or mutating
// target state, falling back to the GCE instance name if no IPv4 address is
// set.
func (g *GCE) Nodename() string {
	if ip4 := g.ipv4.To4(); ip4 != nil {
		return fmt.Sprintf("fuchsia-4201-%02x%02x-%02x%02x", ip4[0], ip4[1], ip4[2], ip4[3])
	}
	return g.instanceName
}

func (g *GCE) Serial() io.ReadWriteCloser {
	return g.serial
}

func (g *GCE) SSHKey() string {
	return g.opts.SSHKey
}

func (g *GCE) UseProductBundles() bool {
	return g.usesStaticLoader()
}

func readStage1ErrorReason(ctx context.Context, socket *serial.SerialSocket, afterPrefix []byte, readTimeout time.Duration) string {
	const maxReasonBytes = 4096
	var reasonBuf []byte
	if nl := bytes.IndexByte(afterPrefix, '\n'); nl >= 0 {
		reasonBuf = afterPrefix[:nl]
	} else {
		reasonBuf = append([]byte(nil), afterPrefix...)
		step := min(readTimeout, 500*time.Millisecond)
		if step <= 0 {
			step = 200 * time.Millisecond
		}
		socket.SetIOTimeout(step)
		chunk := make([]byte, 512)
		for len(reasonBuf) < maxReasonBytes && ctx.Err() == nil {
			n, err := socket.Read(chunk)
			if n > 0 {
				reasonBuf = append(reasonBuf, chunk[:n]...)
				if nl := bytes.IndexByte(reasonBuf, '\n'); nl >= 0 {
					reasonBuf = reasonBuf[:nl]
					break
				}
			}
			if err != nil {
				break
			}
		}
		if len(reasonBuf) > maxReasonBytes {
			reasonBuf = reasonBuf[:maxReasonBytes]
		}
	}
	trimmed := bytes.TrimSpace(reasonBuf)
	// Archivist serial logs format tagged errors as:
	// "[gce-netboot] ERROR: [gce-netboot] ERROR: <err>", so strip an optional
	// duplicate inner prefix after matching the outer one.
	trimmed = bytes.TrimSpace(bytes.TrimPrefix(trimmed, []byte(stage1ErrorPrefix)))
	return string(trimmed)
}

type serialMarkerWaitConfig struct {
	initial       []byte
	targetMarker  []byte
	readTimeout   time.Duration
	nudgeInterval time.Duration
	onStage1Error func()
	wrapCtxErr    func(err error) error
	wrapIOErr     func(err error) error
}

func waitForSerialMarker(ctx context.Context, socket *serial.SerialSocket, cfg serialMarkerWaitConfig) ([]byte, error) {
	errorMarker := []byte(stage1ErrorPrefix)
	keepTail := max(len(cfg.targetMarker), len(errorMarker)) - 1

	scanBuf := func(buf []byte) ([]byte, bool, error) {
		errIdx := bytes.Index(buf, errorMarker)
		targetIdx := bytes.Index(buf, cfg.targetMarker)
		if errIdx >= 0 && (targetIdx < 0 || errIdx < targetIdx) {
			if cfg.onStage1Error != nil {
				cfg.onStage1Error()
			}
			reason := readStage1ErrorReason(ctx, socket, buf[errIdx+len(errorMarker):], cfg.readTimeout)
			if reason == "" {
				return nil, false, errors.New("stage-1 static bootloader failed")
			}
			return nil, false, fmt.Errorf("stage-1 static bootloader failed: %s", reason)
		}
		if targetIdx >= 0 {
			return append([]byte(nil), buf[targetIdx+len(cfg.targetMarker):]...), true, nil
		}
		return nil, false, nil
	}

	var buf []byte
	if len(cfg.initial) > 0 {
		if leftover, matched, err := scanBuf(cfg.initial); err != nil {
			return nil, err
		} else if matched {
			return leftover, nil
		}
		if len(cfg.initial) > keepTail {
			// Retain enough trailing bytes in case either marker straddles
			// initial leftover bytes and the next Read chunk.
			buf = append(buf, cfg.initial[len(cfg.initial)-keepTail:]...)
		} else {
			buf = append(buf, cfg.initial...)
		}
	}

	if ctx.Err() != nil {
		return nil, cfg.wrapCtxErr(ctx.Err())
	}

	stepTimeout := cfg.readTimeout
	if cfg.nudgeInterval > 0 && (stepTimeout <= 0 || cfg.nudgeInterval < stepTimeout) {
		stepTimeout = cfg.nudgeInterval
	}
	if stepTimeout <= 0 {
		stepTimeout = 100 * time.Millisecond
	}
	socket.SetIOTimeout(stepTimeout)
	if stepTimeout != cfg.readTimeout && cfg.readTimeout > 0 {
		defer socket.SetIOTimeout(cfg.readTimeout)
	}

	sendNudge := func() error {
		if _, err := io.WriteString(socket, "\r\n"); err != nil {
			if ctx.Err() != nil {
				return cfg.wrapCtxErr(ctx.Err())
			}
			if errors.Is(err, os.ErrDeadlineExceeded) {
				return nil
			}
			return cfg.wrapIOErr(err)
		}
		return nil
	}

	var lastNudge time.Time
	if cfg.nudgeInterval > 0 {
		if err := sendNudge(); err != nil {
			return nil, err
		}
		lastNudge = time.Now()
	}

	chunk := make([]byte, 4096)
	for {
		if ctx.Err() != nil {
			return nil, cfg.wrapCtxErr(ctx.Err())
		}
		if cfg.nudgeInterval > 0 && time.Since(lastNudge) >= cfg.nudgeInterval {
			if err := sendNudge(); err != nil {
				return nil, err
			}
			lastNudge = time.Now()
		}
		n, err := socket.Read(chunk)
		if n > 0 {
			buf = append(buf, chunk[:n]...)
			if leftover, matched, scanErr := scanBuf(buf); scanErr != nil {
				return nil, scanErr
			} else if matched {
				return leftover, nil
			}
			if len(buf) > keepTail {
				buf = append(buf[:0], buf[len(buf)-keepTail:]...)
			}
		}
		if err != nil {
			if ctx.Err() != nil {
				return nil, cfg.wrapCtxErr(ctx.Err())
			}
			if errors.Is(err, os.ErrDeadlineExceeded) {
				continue
			}
			return nil, cfg.wrapIOErr(err)
		}
	}
}

func (g *GCE) waitForStage1Handoff(ctx context.Context, socket *serial.SerialSocket, readTimeout time.Duration) ([]byte, error) {
	logger.Infof(g.loggerCtx, "waiting for stage-1 static bootloader handoff on serial console")

	g.bootHTTPMu.Lock()
	bootNonce := g.bootNonce
	g.bootHTTPMu.Unlock()
	if bootNonce == "" {
		return nil, errors.New("static bootloader boot_nonce is not initialized")
	}

	return waitForSerialMarker(ctx, socket, serialMarkerWaitConfig{
		targetMarker:  []byte(stage1HandoffPrefix + bootNonce),
		readTimeout:   readTimeout,
		onStage1Error: g.closeBootHTTPServer,
		wrapCtxErr: func(err error) error {
			if errors.Is(err, context.DeadlineExceeded) {
				return fmt.Errorf("timed out waiting for stage-1 static bootloader handoff: %w", err)
			}
			return fmt.Errorf("waiting for stage-1 static bootloader handoff: %w", err)
		},
		wrapIOErr: func(err error) error {
			return fmt.Errorf("failed reading stage-1 serial output: %w", err)
		},
	})
}

func (g *GCE) waitForStage2ConsoleReady(ctx context.Context, socket *serial.SerialSocket, leftover []byte, readTimeout, retryDelay time.Duration) error {
	logger.Infof(g.loggerCtx, "waiting for stage-2 GCE serial console to be ready")

	const consoleCursor = "$ "
	nudgeInterval := retryDelay
	if nudgeInterval <= 0 {
		nudgeInterval = defaultSerialRetryDelay
	}
	wrapCursorErr := func(err error) error {
		return fmt.Errorf("%s: %w", serialconstants.FailedToFindCursorMsg, err)
	}
	_, err := waitForSerialMarker(ctx, socket, serialMarkerWaitConfig{
		initial:       leftover,
		targetMarker:  []byte(consoleCursor),
		readTimeout:   readTimeout,
		nudgeInterval: nudgeInterval,
		wrapCtxErr:    wrapCursorErr,
		wrapIOErr:     wrapCursorErr,
	})
	return err
}

func (g *GCE) startStaticLoader(ctx context.Context) error {
	defer g.closeBootHTTPServer()
	if g.serial == nil {
		return fmt.Errorf("serial is not connected")
	}
	g.bootHTTPMu.Lock()
	bootNonce := g.bootNonce
	g.bootHTTPMu.Unlock()
	if bootNonce == "" {
		return errors.New("static bootloader boot_nonce is not initialized")
	}
	if err := g.StartSerialServer(); err != nil {
		return err
	}

	bootTimeout, readTimeout, retryDelay := g.serialTimeouts()
	bootCtx, cancelBoot := context.WithTimeout(ctx, bootTimeout)
	defer cancelBoot()

	socket, err := serial.NewSocketWithIOTimeout(bootCtx, g.SerialSocketPath(), readTimeout, false)
	if err != nil {
		return err
	}
	closeSocket := true
	defer func() {
		if closeSocket && socket != nil {
			_ = socket.Close()
		}
	}()

	stopClose := context.AfterFunc(bootCtx, func() {
		_ = socket.Close()
	})

	leftover, err := g.waitForStage1Handoff(bootCtx, socket, readTimeout)
	if err != nil {
		stopClose()
		return err
	}
	g.closeBootHTTPServer()

	if err := g.waitForStage2ConsoleReady(bootCtx, socket, leftover, readTimeout, retryDelay); err != nil {
		stopClose()
		return err
	}

	if !stopClose() {
		return fmt.Errorf("%s: %w", serialconstants.FailedToFindCursorMsg, wrapContextErr(ctx, bootCtx.Err()))
	}

	if g.opts.ExpectsSSH {
		closeSocket = false
		return g.provisionSSHKeyWithSocket(ctx, socket, "", readTimeout, retryDelay)
	}
	return nil
}

func (g *GCE) Start(ctx context.Context, _ []string, _ string, _ bool) error {
	if g.usesStaticLoader() {
		return g.startStaticLoader(ctx)
	}
	// If we're running a non-bringup configuration, we need to provision an SSH key.
	if g.opts.ExpectsSSH {
		return g.provisionSSHKey(ctx)
	}
	bootTimeout, readTimeout, retryDelay := g.serialTimeouts()
	socket, err := g.waitForSerialReady(ctx, bootTimeout, readTimeout, retryDelay)
	if socket != nil {
		_ = socket.Close()
	}
	return err
}

func (g *GCE) Stop() error {
	g.closeBootHTTPServer()
	if g.genericFuchsiaTarget != nil {
		g.genericFuchsiaTarget.Stop()
	}
	if g.serial == nil {
		return nil
	}
	return g.serial.Close()
}

func (g *GCE) Wait(context.Context) error {
	return ErrUnimplemented
}

func (g *GCE) SSHClient() (*sshutil.Client, error) {
	addr, err := g.IPv4()
	if err != nil {
		return nil, err
	}

	return g.sshClient(&net.IPAddr{IP: addr}, "gce")
}

func (g *GCE) TestConfig(expectsSSH bool) (any, error) {
	return TestbedConfig(g, expectsSSH, nil)
}
