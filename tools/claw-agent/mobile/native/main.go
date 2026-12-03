//go:build cgo

// Mobile C archive linked into the Tauri host.
package main

/*
#include <stdlib.h>
typedef void (*frame_callback)(const char*);
static inline void deliver(frame_callback cb, char* p) { cb(p); }
*/
import "C"

import (
	"runtime"
	"sync"
	"unsafe"

	"github.com/chowyu12/aiclaw/tools/claw-agent/mobile"
)

type receiver struct{ callback C.frame_callback }

func (r receiver) OnFrame(frame string) {
	p := C.CString(frame)
	C.deliver(r.callback, p)
	C.free(unsafe.Pointer(p))
}

var bridge struct {
	sync.Mutex
	k *mobile.Kernel
}

//export MobileStart
func MobileStart(home, cache, version *C.char, cb C.frame_callback) *C.char {
	bridge.Lock()
	defer bridge.Unlock()
	if bridge.k != nil {
		return nil
	}
	k, err := mobile.OpenWithCache(C.GoString(home), C.GoString(cache), C.GoString(version), receiver{cb})
	if err != nil {
		return C.CString(err.Error())
	}
	bridge.k = k
	return nil
}

//export MobileSend
func MobileSend(frame *C.char) *C.char {
	bridge.Lock()
	defer bridge.Unlock()
	if bridge.k == nil {
		return C.CString("kernel unavailable")
	}
	if err := bridge.k.Send(C.GoString(frame)); err != nil {
		return C.CString(err.Error())
	}
	return nil
}

//export MobileReleaseTag
func MobileReleaseTag(tag **C.char) *C.char {
	value, err := mobile.LatestReleaseTag()
	if err != nil {
		return C.CString(err.Error())
	}
	*tag = C.CString(value)
	return nil
}

//export MobileReleaseURL
func MobileReleaseURL(tag *C.char, backup C.int, url **C.char) *C.char {
	value, err := mobile.ReleaseDownloadURL(C.GoString(tag), runtime.GOOS, backup != 0)
	if err != nil {
		return C.CString(err.Error())
	}
	*url = C.CString(value)
	return nil
}

//export MobileStop
func MobileStop() {
	bridge.Lock()
	defer bridge.Unlock()
	if bridge.k != nil {
		bridge.k.Close()
		bridge.k = nil
	}
}

func main() {}
