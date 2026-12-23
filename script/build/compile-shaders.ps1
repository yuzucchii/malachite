# Compiles the Direct3D shaders of the Windows app into script/build/shaders (needs Windows: d3dcompiler_47.dll).
# script/build.sh runs it when shaders.hlsl changed; the results are in the repository, so other machines can build too.
$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class D3DC {
    [DllImport("d3dcompiler_47.dll", CharSet = CharSet.Unicode)]
    static extern int D3DCompileFromFile(string file, IntPtr defines, IntPtr include,
        [MarshalAs(UnmanagedType.LPStr)] string entry, [MarshalAs(UnmanagedType.LPStr)] string target,
        uint flags1, uint flags2, out IntPtr code, out IntPtr errors);

    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate IntPtr PtrFn(IntPtr self);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate UIntPtr SizeFn(IntPtr self);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)] delegate uint RelFn(IntPtr self);

    static T Slot<T>(IntPtr blob, int i) {
        IntPtr vtbl = Marshal.ReadIntPtr(blob);
        return Marshal.GetDelegateForFunctionPointer<T>(Marshal.ReadIntPtr(vtbl, i * IntPtr.Size));
    }
    static byte[] Bytes(IntPtr blob) {
        IntPtr p = Slot<PtrFn>(blob, 3)(blob);
        int n = (int)Slot<SizeFn>(blob, 4)(blob).ToUInt64();
        byte[] b = new byte[n]; Marshal.Copy(p, b, 0, n);
        Slot<RelFn>(blob, 2)(blob);
        return b;
    }
    public static byte[] Compile(string file, string entry, string target) {
        IntPtr code, err;
        // (ID3DInclude*)1 == D3D_COMPILE_STANDARD_FILE_INCLUDE ; 1<<15 == D3DCOMPILE_OPTIMIZATION_LEVEL3 (fxc /O3)
        int hr = D3DCompileFromFile(file, IntPtr.Zero, new IntPtr(1), entry, target, 1u << 15, 0, out code, out err);
        if (hr < 0) {
            string msg = err != IntPtr.Zero ? System.Text.Encoding.ASCII.GetString(Bytes(err)) : "";
            throw new Exception(String.Format("{0} ({1}): 0x{2:X8} {3}", entry, target, hr, msg));
        }
        if (err != IntPtr.Zero) Bytes(err);
        return Bytes(code);
    }
}
'@
$src = (Resolve-Path "$PSScriptRoot/../../gpui/crates/gpui_renderer_d3d11/src/shaders.hlsl").Path
$dest = New-Item -ItemType Directory "$PSScriptRoot/shaders" -Force
foreach ($module in 'quad','opaque_quad','shadow','path_tile','underline','monochrome_sprite','subpixel_sprite','polychrome_sprite') {
    foreach ($stage in @(@('vertex','vs'), @('fragment','ps'))) {
        $bytes = [D3DC]::Compile($src, "$($module)_$($stage[0])", "$($stage[1])_4_1")
        [System.IO.File]::WriteAllBytes("$dest/$($module)_$($stage[1]).cso", $bytes)
    }
}
(Get-FileHash $src).Hash.ToLowerInvariant() | Set-Content "$dest/shaders.sha256" -Encoding ascii
