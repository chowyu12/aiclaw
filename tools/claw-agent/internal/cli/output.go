package cli

import (
	"bytes"
	"context"
	"io"
	"os"
	"time"
)

const interruptOutputGrace = time.Second

// execOutput keeps writes ordered, but lets the CLI handle signals while the
// downstream reader has stopped draining the pipe. At most one Write can
// remain blocked in the worker until the pipe closes.
type execOutput struct {
	ctx           context.Context
	cancel        context.CancelCauseFunc
	interrupts    <-chan os.Signal
	interruptTurn func() error
	grace         *time.Timer
	writes        chan outputWrite
	results       chan outputResult
}

type outputWrite struct {
	dst  io.Writer
	data []byte
}

type outputResult struct {
	n   int
	err error
}

func newExecOutput(ctx context.Context, interrupts <-chan os.Signal) *execOutput {
	ctx, cancel := context.WithCancelCause(ctx)
	o := &execOutput{
		ctx: ctx, cancel: cancel, interrupts: interrupts,
		writes: make(chan outputWrite), results: make(chan outputResult, 1),
	}
	go func() {
		for {
			select {
			case <-ctx.Done():
				return
			case write := <-o.writes:
				n, err := write.dst.Write(write.data)
				o.results <- outputResult{n, err}
			}
		}
	}()
	return o
}

func (o *execOutput) close() {
	o.cancel(nil)
	if o.grace != nil {
		o.grace.Stop()
	}
}

func (o *execOutput) startGrace() {
	o.grace = time.AfterFunc(interruptOutputGrace, func() { o.cancel(ErrInterrupted) })
}

func (o *execOutput) interrupt() error {
	if o.interruptTurn == nil || o.grace != nil {
		o.cancel(ErrInterrupted)
		return ErrInterrupted
	}
	o.startGrace()
	return o.interruptTurn()
}

type execStream struct {
	output *execOutput
	dst    io.Writer
}

func (s execStream) Write(p []byte) (int, error) {
	o := s.output
	if err := context.Cause(o.ctx); err != nil {
		return 0, err
	}
	// The caller may reuse p once Write returns, even if the sink is still blocked.
	select {
	case o.writes <- outputWrite{s.dst, bytes.Clone(p)}:
	case <-o.ctx.Done():
		return 0, context.Cause(o.ctx)
	}
	for {
		select {
		case result := <-o.results:
			return result.n, result.err
		case <-o.ctx.Done():
			return 0, context.Cause(o.ctx)
		case <-o.interrupts:
			if err := o.interrupt(); err != nil {
				o.cancel(err)
				return 0, err
			}
		}
	}
}
