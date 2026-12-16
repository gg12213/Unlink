using System;
using System.Runtime.InteropServices;
using System.Text;
public static class UnlinkRootDevice {
    [StructLayout(LayoutKind.Sequential)]
    struct DevInfo { public int Size; public Guid Class; public int Inst; public IntPtr Reserved; }
    [DllImport("setupapi.dll", SetLastError = true)]
    static extern IntPtr SetupDiCreateDeviceInfoList(ref Guid cls, IntPtr hwnd);
    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool SetupDiCreateDeviceInfoW(IntPtr set, string name, ref Guid cls, string desc, IntPtr hwnd, int flags, ref DevInfo data);
    [DllImport("setupapi.dll", SetLastError = true)]
    static extern bool SetupDiSetDeviceRegistryPropertyW(IntPtr set, ref DevInfo data, int prop, byte[] buf, int size);
    [DllImport("setupapi.dll", SetLastError = true)]
    static extern bool SetupDiCallClassInstaller(int func, IntPtr set, ref DevInfo data);
    [DllImport("setupapi.dll")]
    static extern bool SetupDiDestroyDeviceInfoList(IntPtr set);
    [DllImport("newdev.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool UpdateDriverForPlugAndPlayDevicesW(IntPtr hwnd, string hwid, string inf, int flags, out bool reboot);
    static int Last() { int e = Marshal.GetLastWin32Error(); return e == 0 ? -1 : e; }
    public static int Create(string hwid, string inf) {
        Guid media = new Guid("4d36e96c-e325-11ce-bfc1-08002be10318");
        IntPtr set = SetupDiCreateDeviceInfoList(ref media, IntPtr.Zero);
        if (set == new IntPtr(-1)) return Last();
        try {
            DevInfo data = new DevInfo();
            data.Size = Marshal.SizeOf(typeof(DevInfo));
            if (!SetupDiCreateDeviceInfoW(set, "MEDIA", ref media, null, IntPtr.Zero, 1, ref data)) return Last();
            byte[] ids = Encoding.Unicode.GetBytes(hwid + "\0\0");
            if (!SetupDiSetDeviceRegistryPropertyW(set, ref data, 1, ids, ids.Length)) return Last();
            if (!SetupDiCallClassInstaller(0x19, set, ref data)) return Last();
            bool reboot;
            if (!UpdateDriverForPlugAndPlayDevicesW(IntPtr.Zero, hwid, inf, 0, out reboot)) {
                int e = Last();
                SetupDiCallClassInstaller(5, set, ref data);
                return e;
            }
            return reboot ? 3010 : 0;
        } finally { SetupDiDestroyDeviceInfoList(set); }
    }
}
