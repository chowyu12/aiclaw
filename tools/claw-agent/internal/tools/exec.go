package tools

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"regexp"
	"runtime"
	"strings"
	"time"

	"github.com/chowyu12/aiclaw/internal/i18n"
	"github.com/chowyu12/aiclaw/tools/claw-agent/internal/protocol"
)

const (
	// waitDelay 是「进程已经退了，但还有人攥着输出管道」时再等多久。
	//
	// 不设这个的话 Wait 会一直等下去——踩过：git 挂着等凭据，超时杀掉了
	// 直接子进程，作为孙进程的 git 活下来并继续占着管道，那一步就永远
	// 停在「执行中」。见 process_unix.go 的说明。
	waitDelay = 3 * time.Second

	defaultExecTimeout = 60 * time.Second
	maxExecTimeout     = 10 * time.Minute
	maxExecOutput      = MaxOutputPreview
)

// dangerousCommands 是硬拒绝名单：命中即失败，**没有「仍然执行」的选项**。
//
// 这份名单沿用 早期实现里的 workspacetools，那边跑在 Sandbox 里都拦，
// 这里没有沙箱更得拦。名单里的命令没有任何合法的 Agent 使用场景。
// 它是应用层字符串匹配，绕过并不难——它防的是模型「顺手」写出这些命令，
// 不防有意规避。有意规避这一层挡不住，只能靠审批。
var dangerousCommands = []string{
	"rm -rf /", "rm -rf /*", "rm -rf ~", "rm -rf $home", "mkfs", "dd if=",
	":(){:|:&};:", "> /dev/sda", "chmod -r 777 /", "chown -r", "shutdown", "reboot",
	"halt", "poweroff", "init 0", "init 6", "kill -9 1", "useradd", "userdel",
	"usermod", "passwd", "visudo", "iptables -f", "iptables -x", "nft flush",
	"crontab -r", "systemctl disable", "> /etc/", "tee /etc/", "mount ", "umount ",
	"fdisk ", "parted ", "wipefs", "diskutil erase", "format c:", "del /f /s /q c:\\",
	"rd /s /q c:\\", "remove-item -recurse -force c:\\",
}

// riskyCommands 是「要先问一句」的名单。
//
// 默认档位下普通命令不再逐条审批——每次 `ls`、`go test` 都弹框，只会把用户
// 训练成闭眼点「允许」，那比少问一次危险。但有一类命令即使不在硬拒绝名单上，
// 做错了也很难收回：删东西、提权、改系统设置、把网上的脚本直接喂给 shell、
// 往外推代码。这些问一句。curl / wget 不在名单里整条拦，而是按「送数据出去 /
// 落盘」判，见 transferRisk。
//
// 和硬拒绝名单一样，它是字符串匹配，**防的是「顺手写出来」，不防有意规避**。
// 有意规避这一层挡不住——挡得住的只有沙箱，而这一版没有。
var riskyCommands = []string{
	"rm -r", "rm -f", "rmdir", "sudo ", "su ", "doas ",
	"chmod ", "chown ", "chgrp ",
	"nc ", "ssh ", "scp ", "rsync ",
	"git push", "git reset --hard", "git clean", "git checkout --",
	"npm publish", "npm i -g", "npm install -g", "pip install", "brew install",
	"docker ", "kubectl ", "launchctl", "defaults write", "killall", "pkill",
	"truncate ", "shred ", "mv /", "cp -r /",
}

// riskyReason 返回这条命令为什么要问；不需要问时返回空串。
func riskyReason(command string) string {
	normalized := strings.ToLower(strings.Join(strings.Fields(command), " "))
	// 管道进 shell 是最典型的一条：curl 本身已经在名单里，但
	// `xxx | sh` 这种把任意内容当脚本执行的形状要单独认出来。
	for _, pipe := range []string{"| sh", "| bash", "| zsh", "|sh", "|bash"} {
		if strings.Contains(normalized, pipe) {
			return i18n.D("把下载的内容直接交给 shell 执行")
		}
	}
	for _, pattern := range riskyCommands {
		if strings.Contains(normalized, pattern) {
			return i18n.D("命令里有 {pattern}", "pattern", strings.TrimSpace(pattern))
		}
	}
	return transferRisk(normalized)
}

// wgetToStdout 认出 wget 把内容写到标准输出的几种写法：-O-、-qO-、-O -、--output-document=-。
// 命令已小写，所以 -O 在这里是 -o。
func wgetToStdout(normalized string) bool {
	for _, token := range strings.Fields(normalized) {
		if token == "--output-document=-" || (strings.HasPrefix(token, "-") && !strings.HasPrefix(token, "--") && strings.HasSuffix(token, "o-")) {
			return true
		}
	}
	return strings.Contains(normalized, " -o - ") || strings.Contains(normalized, "--output-document -")
}

// transferRisk 判 curl / wget：**只读的 GET 不问，往外送数据或往盘上落文件才问。**
//
// 早先整个 curl 都在名单里，结果是无人值守会话里任何 curl 都失败，而同样的请求
// 换成 python urllib 一路畅通——规则拦不住联网，只增加摩擦，模型还把它误判成
// 「URL 里带 & 会被拦」。真正值得问的是两件事：把本机的东西送出去（-d/-F/-T/PUT/POST），
// 以及把网上的东西落到盘上（-o/-O/--output/重定向）。
func transferRisk(normalized string) string {
	isCurl := strings.HasPrefix(normalized, "curl ") || strings.Contains(normalized, " curl ") ||
		strings.Contains(normalized, ";curl ") || strings.Contains(normalized, "|curl ") || strings.Contains(normalized, "&&curl ")
	isWget := strings.HasPrefix(normalized, "wget ") || strings.Contains(normalized, " wget ")
	if !isCurl && !isWget {
		return ""
	}
	sending := []string{" -d ", " --data", " -f ", " --form", " -t ", " --upload-file", " -x post", " -x put", " -x patch", " -x delete", " --post-data", " --post-file", " --method=post", " --method=put"}
	for _, flag := range sending {
		if strings.Contains(normalized+" ", flag) {
			return i18n.D("把数据发到外部地址")
		}
	}
	saving := []string{" -o ", " --output", " --remote-name", " -j ", " --output-document"}
	for _, flag := range saving {
		if strings.Contains(normalized+" ", flag) {
			return i18n.D("把下载的内容写到磁盘")
		}
	}
	if isWget && !wgetToStdout(normalized) {
		// wget 默认就是落盘（不带 -O- 的话）。
		return i18n.D("wget 默认把下载的内容写到磁盘")
	}
	if strings.Contains(normalized, " > ") || strings.Contains(normalized, " >> ") {
		return i18n.D("把下载的内容写到磁盘")
	}
	return ""
}

func checkDangerous(command string) error {
	normalized := strings.ToLower(strings.Join(strings.Fields(command), " "))
	for _, pattern := range dangerousCommands {
		if strings.Contains(normalized, pattern) {
			return i18n.E("命令包含被禁止的操作（{pattern}），已拒绝执行", "pattern", strings.TrimSpace(pattern))
		}
	}
	return nil
}

// RegisterExecTool 登记命令执行工具。
func RegisterExecTool(registry *Registry) error {
	return registry.Register(Tool{
		Name: "run_command",
		Description: "Run a shell command and return its output. The command runs in the session workspace " +
			"(the user's home directory when no workspace is set), directly on the user's machine. " +
			"Commands that delete, escalate privileges or change system settings ask the user for confirmation first. " +
			"When you need several steps in a row (cd somewhere and run, source a file and run), use the session parameter; " +
			"otherwise every command gets a fresh shell and a previous cd has no effect.",
		Effect: EffectExec,
		Schema: schema(map[string]any{
			"command": map[string]any{"type": "string", "description": "The full command line"},
			"cwd": map[string]any{
				"type": "string", "description": "Directory to run in; omit to use the session workspace (or the home directory if none is set)",
			},
			"timeout_seconds": map[string]any{
				"type": "integer", "description": "Timeout in seconds, default 60, at most 600", "minimum": 1, "maximum": 600,
			},
			"reason": map[string]any{
				"type": "string", "description": "One sentence on why you are running this; shown to the user to help them decide whether to allow it",
			},
			"session": map[string]any{
				"type": "string",
				"description": "Persistent shell session: pass \"new\" to open one, or the id returned last time to keep using it. " +
					"cd, export and source persist within a session. Omit for a one-off command.",
			},
		}, "command"),
		Handler: runCommand,
	})
}

var partialCommand = regexp.MustCompile(`(?:^|[|;&]\s*)(?:head\b|tail\b|sed\s+-n\b)`)

func runCommand(ctx context.Context, raw json.RawMessage, env *Env) (result string, err error) {
	var args struct {
		Command        string `json:"command"`
		Cwd            string `json:"cwd"`
		TimeoutSeconds int    `json:"timeout_seconds"`
		Reason         string `json:"reason"`
		Session        string `json:"session"`
	}
	if err := decodeArgs(raw, &args); err != nil {
		return "", err
	}
	command := strings.TrimSpace(args.Command)
	if command == "" {
		return "", i18n.E("command 不能为空")
	}
	defer func() {
		if partialCommand.MatchString(command) {
			result += "\nPartial command selection: this command appears to use head/tail/sed -n. Its output may only be a selected portion of the source; inspect relevant source fields/pages before concluding data is absent. A retained copy only contains what this command printed."
		}
	}()
	if err := checkDangerous(command); err != nil {
		return "", err
	}

	cwd := env.Base()
	if strings.TrimSpace(args.Cwd) != "" {
		resolved, err := env.ResolveRead(args.Cwd)
		if err != nil {
			return "", err
		}
		cwd = resolved
	}
	// 目录不存在要**在这里**说清楚。交给 exec 的话，Go 报的是
	// 「fork/exec <解释器>: no such file or directory」——那句话指向可执行文件，
	// 而真正不存在的是工作目录。实测模型据此判断「sandbox-exec 没装」，
	// 然后朝着完全错误的方向修了好几轮。
	if info, statErr := os.Stat(cwd); statErr != nil || !info.IsDir() {
		return "", i18n.E("执行目录不存在：{dir}", "dir", cwd)
	}

	// auto independently reviews every command, including those static rules miss.
	// Legacy on-write keeps its rule-based behavior; always asks for every command.
	//
	// detail 带完整命令与目录，不截断：用户要判断的就是这一行。
	policy := env.currentPolicy()
	effect := EffectExec
	reason := args.Reason
	if risk := riskyReason(command); risk == "" && policy != protocol.ApprovalAlways && policy != protocol.ApprovalAuto {
		effect = EffectRead
	} else if risk != "" {
		if reason == "" {
			reason = risk
		} else {
			reason = i18n.D("{reason}（{risk}）", "reason", reason, "risk", risk)
		}
	}
	manual, err := env.authorize(
		ctx, policy, effect, protocol.ApprovalExec,
		i18n.D("执行命令"), command+"\n"+i18n.D("（在 {dir} 下执行）", "dir", cwd), reason, "",
	)
	if err != nil {
		return "", err
	}

	timeout := defaultExecTimeout
	if args.TimeoutSeconds > 0 {
		timeout = time.Duration(args.TimeoutSeconds) * time.Second
		if timeout > maxExecTimeout {
			timeout = maxExecTimeout
		}
	}
	// 常驻会话：状态留着，所以 cd / export / source 才有意义。
	// 审批与危险名单在上面都已经走过了，这里只是换一种执行方式。
	if session := strings.TrimSpace(args.Session); session != "" {
		if env.Shells == nil {
			return "", i18n.E("当前环境不支持常驻 shell 会话")
		}
		output, id, err := env.Shells.Run(ctx, session, command, env, timeout)
		if err != nil {
			return output, err
		}
		return output + "\n" + i18n.D("（常驻会话 {id}；下次传 session=\"{id}\" 继续用它）", "id", id), nil
	}

	execCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	// 用户点过「允许」的不进沙箱：那正是审批的含义——他看着这条命令批准了它，
	// 再拦一道只会让「我明明同意了它却失败」。没问过的那些才套沙箱。
	sandboxed := (effect == EffectRead || (policy == protocol.ApprovalAuto && !manual)) && env.Sandbox && SandboxAvailable()
	cmd := shellCommand(execCtx, command)
	if sandboxed {
		cmd = sandboxedShellCommand(execCtx, command, env)
	}
	cmd.Dir = cwd
	env.setCommandTemp(cmd)
	stdout, stderr := OutputBuffer{Complete: true}, OutputBuffer{Complete: true}
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr

	runErr := cmd.Run()

	redact := env.commandRedactor()
	var builder strings.Builder
	if stdout.Len() > 0 {
		builder.WriteString(redact(stdout.String(), stdout.Complete))
	}
	if stderr.Len() > 0 {
		if builder.Len() > 0 {
			builder.WriteString("\n")
		}
		builder.WriteString("[stderr]\n")
		builder.WriteString(redact(stderr.String(), stderr.Complete))
	}
	output := OutputPreview(ctx, builder.String(), maxExecOutput, stdout.Complete && stderr.Complete && execCtx.Err() == nil && !errors.Is(runErr, exec.ErrWaitDelay), env.SaveOutput)

	if runErr != nil && sandboxed && strings.Contains(output, "Operation not permitted") {
		// 沙箱拒绝时系统只说 "Operation not permitted"，看起来像权限配错了。
		// 补一句说清是谁拦的、怎么办，否则模型会反复重试同一条命令。
		// 开头的「[沙箱]」随语言变（英文是 [Sandbox]）；只有测试认它，测试跑在默认的中文下。
		output += "\n" + i18n.D("[沙箱] 这条命令想写工作区之外的地方，或者读凭据目录，已被拦下。（工具链缓存不在限制内，go/npm/cargo 照常可用。）要往别处写，请用户把会话工作区指到那儿，或者在「配置 → 执行」里临时关掉沙箱；**不要自己造一套临时目录绕过去**——那会让用户下次还得重来一遍。")
	}
	if errors.Is(runErr, exec.ErrWaitDelay) {
		// 命令**本身已经结束**了，只是它拉起的后台进程还攥着输出管道。
		// 这不是失败：该给的输出都在手上，接着等下去才是错的
		//（踩过：一个挂着等凭据的 git 让那一步永远停在「执行中」）。
		return output + "\n" + i18n.D("（命令已结束；它启动的后台进程还在跑，不再等它的输出）"), nil
	}
	if runErr != nil {
		if errors.Is(execCtx.Err(), context.DeadlineExceeded) {
			return output, i18n.E("命令超过 {timeout} 未结束，已终止", "timeout", timeout)
		}
		var exitErr *exec.ExitError
		if errors.As(runErr, &exitErr) {
			// 非零退出不算工具故障：把退出码和输出一起给模型，它自己判断。
			return output + "\n" + i18n.D("[退出码 {code}]", "code", exitErr.ExitCode()), nil
		}
		return output, fmt.Errorf("%s: %w", i18n.D("启动命令失败"), runErr)
	}
	if output == "" {
		return i18n.D("（命令执行完成，无输出）"), nil
	}
	return output, nil
}

// sandboxedShellCommand 把命令包进 sandbox-exec。
//
// 策略用 -p 直接传，不落临时文件：落文件就多一处要清理、要防篡改的东西，
// 而策略本身不长。
func sandboxedShellCommand(ctx context.Context, command string, env *Env) *exec.Cmd {
	granted := []string(nil)
	if env.Grants != nil {
		granted = env.Grants()
	}
	profile := buildSandboxProfile(env.Workspace, env.Home, env.ProtectedPaths, granted)
	return prepareContext(exec.CommandContext(ctx, sandboxExecPath, "-p", profile, "/bin/sh", "-c", command))
}

func shellCommand(ctx context.Context, command string) *exec.Cmd {
	if runtime.GOOS == "windows" {
		return prepareContext(exec.CommandContext(
			ctx, "powershell", "-NoProfile", "-NonInteractive", "-Command", command,
		))
	}
	return prepareContext(exec.CommandContext(ctx, "/bin/sh", "-c", command))
}

/*
prepare 给每条命令装上三件事：进程组、收尾时限、非交互环境。

第三件是因为**挂住的命令多半是在等输入**：git 要密码、ssh 要 passphrase。
Agent 这边没有终端，等下去不会有人回答，只会把一轮卡死到超时。让它们
直接失败，模型拿到「需要凭据」这个明确的错误，还能换个做法。
*/
func prepare(cmd *exec.Cmd) *exec.Cmd {
	configureProcessGroup(cmd)
	cmd.WaitDelay = waitDelay
	env := cmd.Environ()
	filtered := env[:0]
	for _, value := range env {
		name, _, _ := strings.Cut(value, "=")
		switch strings.ToUpper(name) {
		case "AICLAW_LLM_KEY", "AICLAW_MASTER_KEY":
			continue // Kernel credentials do not belong in tool subprocesses.
		}
		filtered = append(filtered, value)
	}
	cmd.Env = append(filtered,
		// git 不要弹凭据提示，直接失败。
		"GIT_TERMINAL_PROMPT=0",
		// ssh 同理：agent 里的密钥照常能用，只是不再等人输密码。
		"GIT_SSH_COMMAND=ssh -oBatchMode=yes",
		// 有些工具认这个来判断「现在没人盯着」。
		"CI=1",
	)
	return cmd
}

func (e *Env) setCommandTemp(cmd *exec.Cmd) {
	if e.ScratchDir != "" {
		cmd.Env = append(cmd.Environ(), "AICLAW_TMPDIR="+e.ScratchDir, "TMPDIR="+e.ScratchDir, "TMP="+e.ScratchDir, "TEMP="+e.ScratchDir)
	}
}

// prepareContext 是 prepare 加上「ctx 取消时按进程组杀」。
// 只用在 CommandContext 建出来的命令上。
func prepareContext(cmd *exec.Cmd) *exec.Cmd {
	prepare(cmd)
	cancelByProcessGroup(cmd)
	return cmd
}
