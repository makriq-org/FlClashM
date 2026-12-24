//go:build !cgo

package main

type nocgoConcordDriver struct{}

func defaultConcordDriver() concordDriver {
	return nocgoConcordDriver{}
}

func (nocgoConcordDriver) Start() error {
	return errConcordUnavailable
}

func (nocgoConcordDriver) SetPlatformHost(*concordPlatformCallbacks) error {
	return errConcordUnavailable
}

func (nocgoConcordDriver) Open(func([]byte) bool, func()) (concordSession, error) {
	return nil, errConcordUnavailable
}

func (nocgoConcordDriver) AdoptFD(int) (uint64, error) {
	return 0, errConcordUnavailable
}
