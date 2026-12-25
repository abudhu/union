using System.ComponentModel;
using System.Diagnostics;
using System.Text;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace Union;

internal sealed record Snapshot(string State, string Message, string Mac, string Pin, string Bind,
    string Codec, int Mbps, int Fps, string? Clipboard, int? Remaining, string Reports, bool Saved,
    string? Files, string? Images, [property: JsonPropertyName("playback_audio")] bool PlaybackAudio,
    bool Administrator);

// Only the Rust controller owns the reviewed group and the host's stop handle.
// The window owns its stdin; closing it revokes the group even during startup.
internal sealed class Controller : IDisposable
{
    private static readonly JsonSerializerOptions Json = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.CamelCase,
        RespectRequiredConstructorParameters = true,
        RespectNullableAnnotations = true,
        UnmappedMemberHandling = JsonUnmappedMemberHandling.Disallow
    };
    private static readonly UTF8Encoding Encoding = new(false, true);
    private readonly Process process = new();
    private readonly CancellationTokenSource lifetime = new();
    private StreamWriter? input;
    private bool closed;

    public async Task Run(Action<Snapshot> render, Action<string> lost)
    {
        var folder = Path.GetFullPath(Path.Combine(AppContext.BaseDirectory, ".."));
        process.StartInfo = new(Path.Combine(folder, "union-desktop.exe"))
        {
            WorkingDirectory = folder, UseShellExecute = false, CreateNoWindow = true,
            RedirectStandardInput = true, RedirectStandardOutput = true,
            StandardInputEncoding = Encoding, StandardOutputEncoding = Encoding
        };
        try
        {
            process.Start();
            input = process.StandardInput;
            while (!closed && await process.StandardOutput.ReadLineAsync(lifetime.Token) is string line)
            {
                if (closed) return;
                var report = JsonSerializer.Deserialize<Snapshot>(line, Json) ?? throw new JsonException();
                if (report.State is not ("idle" or "import" or "review" or "starting" or "ready" or "connected"
                    or "saving" or "retry" or "stopping" or "fatal")) throw new JsonException();
                render(report);
                if (report.State == "fatal") return;
            }
            if (!closed) lost("Controller closed. Check that Union is not already running and open it as a standard user.");
        }
        catch (OperationCanceledException) when (closed) { }
        catch (Exception e) when (e is IOException or Win32Exception or JsonException or DecoderFallbackException)
        {
            if (!closed) lost("Could not communicate with the desktop controller. Close Union and check the installation.");
        }
        finally
        {
            Dispose();
        }
    }

    // One short user command at a time. Don't run confirmation dialogs on the
    // read loop: the controller may still report a failure during a dialog.
    public async Task<bool> Send(object command)
    {
        if (closed || input is not { } writer) return false;
        try
        {
            await writer.WriteLineAsync(JsonSerializer.Serialize(command));
            return true; // Process.StandardInput uses AutoFlush.
        }
        catch (Exception e) when (e is IOException or ObjectDisposedException) { return false; }
    }

    public void Dispose()
    {
        if (closed) return;
        closed = true;
        lifetime.Cancel();
        input?.BaseStream.Dispose();
        process.Dispose();
        lifetime.Dispose();
    }
}
