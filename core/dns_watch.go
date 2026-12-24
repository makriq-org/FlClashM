package main

import (
	"time"

	D "github.com/miekg/dns"
)

const (
	initiatorRule   = "rule"
	initiatorProxy  = "proxy"
	initiatorDirect = "direct"
	initiatorApp    = "app"
)

type dnsQueryRecord struct {
	Question  D.Question
	Msg       *D.Msg
	Err       error
	Initiator string
	Upstream  string
	Cached    bool
	Start     time.Time
}
