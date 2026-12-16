// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package expectation

import "go.fuchsia.dev/fuchsia/src/connectivity/network/testing/conformance/expectation/outcome"

var tcpcorev6Expectations map[AnvlCaseNumber]outcome.Outcome = map[AnvlCaseNumber]outcome.Outcome{
	{1, 1}:  Pass,
	{1, 2}:  Pass,
	{1, 3}:  Pass,
	{1, 4}:  Pass,
	{1, 5}:  Pass,
	{1, 17}: Pass,
	{1, 18}: Pass,
	{1, 19}: Pass,
	{1, 20}: Pass,
	{1, 21}: Pass,
	{1, 22}: Fail,
	{1, 23}: Fail,
	{1, 24}: Fail,
	{1, 25}: Pass,
	{1, 26}: Pass,
	{1, 27}: Pass,
	{2, 1}:  Pass,
	{2, 2}:  Pass,
	{2, 17}: Pass,
	{2, 18}: Pass,
	{2, 19}: Pass,
	{2, 20}: Pass,
	{3, 1}:  Pass,
	{3, 2}:  Pass,
	{3, 3}:  Pass,
	{3, 4}:  Pass,
	{3, 6}:  Pass,
	{3, 7}:  Fail,
	{3, 8}:  Pass,
	{3, 17}: Pass,
	{3, 18}: Fail,
	{3, 19}: Fail,
	{3, 20}: Fail,
	{3, 21}: Fail,
	{3, 22}: Fail,
	{3, 23}: Fail,
	{4, 1}:  Pass,
	{4, 17}: AnvlSkip, // IPv4 test, but this is the IPv6 suite.
	{4, 20}: Pass,
	{4, 21}: Pass,
	{4, 22}: Pass,
	{4, 24}: Pass,
	{4, 25}: Pass,
	{4, 26}: Pass,
	{4, 27}: Pass,
	{4, 28}: Pass,
	{4, 29}: Pass,
	{4, 30}: Pass,
	{5, 18}: Pass,
	{5, 19}: Pass,
	{5, 20}: Pass,
	// TODO(https://fxbug.dev/42181094): Figure out why ANVL crashes.
	{5, 21}: Skip,
	{5, 22}: Pass,
	{5, 23}: Pass,
	{5, 24}: Fail,
	{5, 25}: Fail,
	{5, 26}: Pass,
	{6, 17}: Fail,
	{6, 18}: Pass,
	{6, 20}: Pass,
	{6, 22}: Pass,
	{6, 23}: Pass,
	{6, 24}: Fail,
	{6, 25}: Fail,
	{6, 26}: Fail,
	{6, 27}: Pass,
	{6, 28}: Fail,
	{6, 29}: Fail,
	{6, 31}: Fail,
	{6, 32}: Fail,
	{7, 18}: Fail,
	{7, 22}: Fail,
	{7, 26}: Fail,
	{8, 1}:  Pass,
	{8, 2}:  Pass,
	{8, 17}: Pass,
	// After sending an invalid RST (without ACK) in response to the initial
	// SYN, ANVL waits up to TCP Max Response Time (2s) for no response.
	// Netstack3's first SYN retransmit (RFC 6298 initial RTO of 1s) restarts
	// ANVL's 2s wait timer, placing the second SYN retransmit (2s backoff) on
	// the exact timer expiration boundary. If ANVL's timer expires just before
	// that retransmit arrives, ANVL sends SYN,ACK and immediately reads the
	// in-flight SYN while waiting for ACK, failing the test.
	{8, 18}:  Flaky,
	{8, 19}:  Pass,
	{8, 20}:  Pass,
	{8, 21}:  Pass,
	{8, 22}:  Fail,
	{8, 23}:  Fail,
	{8, 24}:  Fail,
	{8, 25}:  Fail,
	{8, 26}:  Fail,
	{8, 27}:  Fail,
	{8, 28}:  Fail,
	{8, 29}:  Fail,
	{9, 17}:  Pass,
	{9, 18}:  Pass,
	{9, 19}:  Pass,
	{9, 20}:  Pass,
	{9, 21}:  Pass,
	{9, 22}:  Pass,
	{9, 27}:  Pass,
	{10, 21}: Fail,
	{10, 22}: Fail,
	{10, 23}: Pass,
	{10, 24}: Fail,
	{10, 25}: Fail,
	{10, 26}: Pass,
	{11, 18}: Pass,
	{11, 19}: Pass,
	{11, 20}: Pass,
	{11, 21}: Pass,
	{11, 22}: Fail,
	{11, 23}: Pass,
	{11, 24}: Fail,
	{11, 25}: Fail,
	{11, 26}: Pass,
	{11, 27}: Pass,
	{11, 28}: Pass,
	{11, 29}: Pass,
	{12, 1}:  Fail,
	{12, 2}:  Pass,
	{12, 3}:  Pass,
	{12, 4}:  Fail,
	// TODO(https://fxbug.dev/42181094): Figure out why ANVL crashes.
	{12, 17}: Skip,
	// TODO(https://fxbug.dev/42181094): Figure out why ANVL crashes.
	{12, 18}: Skip,
	{12, 19}: AnvlSkip, // IPv4 test, but this is the IPv6 suite.
	{12, 20}: AnvlSkip, // IPv4 test, but this is the IPv6 suite.
	{12, 21}: Pass,
	{12, 22}: AnvlSkip, // IPv4 test, but this is the IPv6 suite.
	{12, 23}: Pass,
	{12, 24}: AnvlSkip, // IPv4 test, but this is the IPv6 suite.
	{12, 25}: AnvlSkip, // IPv4 test, but this is the IPv6 suite.
	{12, 26}: Pass,
	{12, 27}: Pass,
	{12, 28}: Pass,
	{12, 29}: Pass,
	{12, 30}: Pass,
	// TODO(https://fxbug.dev/42181094): Figure out why ANVL crashes.
	{12, 31}: Skip,
	{13, 1}:  Pass,
	{13, 2}:  Pass,
	{13, 4}:  Pass,
	{13, 5}:  Pass,
	{13, 17}: Pass,
	{13, 18}: Pass,
	{13, 19}: Pass,
	{13, 20}: Pass,
	{13, 21}: Pass,
	{14, 19}: Pass,
	{14, 20}: Pass,
	{15, 20}: AnvlSkip, // IPv4 test, but this is the IPv6 suite.
	{15, 21}: AnvlSkip, // IPv4 test, but this is the IPv6 suite.
	{15, 22}: Pass,
	{15, 24}: Pass,
	// Netstack3 uses an initial RTO of 1s (RFC 6298), whereas ANVL expects 3s
	// (RFC 1122).
	{15, 25}: Fail,
	// Netstack3 uses an initial RTO of 1s (RFC 6298), whereas ANVL expects 3s
	// (RFC 1122).
	{15, 26}: Fail,
	{15, 27}: Fail,
	{15, 28}: Flaky,
	{15, 29}: Pass,
	{15, 30}: AnvlSkip, // IPv4 test, but this is the IPv6 suite.
	{16, 17}: Pass,
	{16, 18}: Pass,
	{16, 19}: Fail,
	{16, 20}: Pass,
	{16, 21}: Pass,
	{16, 22}: Pass,
	{17, 17}: Fail,
	{17, 18}: Fail,
	{17, 19}: Pass,
	{17, 20}: Pass,
	{18, 17}: Pass,
	{18, 21}: Pass,
	{19, 17}: Skip, // Tests setting Urgent pointer on send which is obsolete.
	{19, 20}: Skip, // Tests a clause in RFC 1122 that was removed in RFC 9293.
	{19, 21}: Skip, // Tests setting Urgent pointer on send which is obsolete.
	{19, 22}: Skip, // Tests a clause in RFC 793 that was removed in RFC 9293.
	{19, 23}: Skip, // Tests setting Urgent pointer on send which is obsolete.
	{20, 17}: Pass,
	{20, 18}: Pass,
	{20, 19}: Pass,
	{20, 20}: Pass,
	{23, 1}:  Pass,
	{23, 2}:  Pass,
	{23, 3}:  AnvlSkip, // IPv4 test, but this is the IPv6 suite.
	{23, 4}:  Pass,
	{23, 5}:  AnvlSkip, // IPv4 test, but this is the IPv6 suite.
	{23, 6}:  AnvlSkip, // IPv4 test, but this is the IPv6 suite.
}
