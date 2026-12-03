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
	"fmt"
	"net/http"
	"strings"
	"sync"
	"time"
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
	const prefix = "/chowyu12/aiclaw/releases/tag/"
	client := http.Client{Timeout: 8 * time.Second, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}
	resp, err := client.Head("https://github.com/chowyu12/aiclaw/releases/latest")
	if err != nil {
		return C.CString(err.Error())
	}
	defer resp.Body.Close()
	if resp.StatusCode < 300 || resp.StatusCode >= 400 {
		return C.CString(fmt.Sprintf("发布页 HTTP %d", resp.StatusCode))
	}
	location, err := resp.Location()
	if err != nil || location.Scheme != "https" || location.Host != "github.com" || !strings.HasPrefix(location.Path, prefix) {
		return C.CString("发布页未返回有效的版本地址")
	}
	*tag = C.CString(strings.TrimPrefix(location.Path, prefix))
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
