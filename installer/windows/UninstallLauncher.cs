using System;
using System.Diagnostics;
using System.IO;
using System.Text;
using System.Windows.Forms;

static class Program
{
    [STAThread]
    static void Main(string[] args)
    {
        try
        {
            string baseDir = AppDomain.CurrentDomain.BaseDirectory;
            string ps1 = Path.Combine(baseDir, "Uninstall-VoIceChange.ps1");
            if (!File.Exists(ps1))
            {
                ps1 = Path.Combine(baseDir, "installer_files", "Uninstall-VoIceChange.ps1");
            }
            if (!File.Exists(ps1))
            {
                MessageBox.Show(
                    "Приложение VoIceChange Manager не установлено или файлы удаления отсутствуют.",
                    "Удаление VoIceChange Manager",
                    MessageBoxButtons.OK,
                    MessageBoxIcon.Information
                );
                return;
            }

            StringBuilder sb = new StringBuilder();
            sb.Append("-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -STA -File \"");
            sb.Append(ps1);
            sb.Append("\"");
            foreach (string a in args)
            {
                sb.Append(" \"");
                sb.Append(a.Replace("\"", "\\\""));
                sb.Append("\"");
            }

            ProcessStartInfo psi = new ProcessStartInfo();
            psi.FileName = "powershell.exe";
            psi.Arguments = sb.ToString();
            psi.WorkingDirectory = Path.GetDirectoryName(ps1);
            psi.UseShellExecute = false;
            psi.CreateNoWindow = true;
            psi.WindowStyle = ProcessWindowStyle.Hidden;
            Process.Start(psi);
        }
        catch (Exception ex)
        {
            MessageBox.Show(
                "Не удалось запустить мастер удаления:\n" + ex.Message,
                "Ошибка удаления VoIceChange Manager",
                MessageBoxButtons.OK,
                MessageBoxIcon.Error
            );
        }
    }
}
