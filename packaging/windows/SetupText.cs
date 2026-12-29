using System.Collections.Generic;
using System.Globalization;

internal sealed class SetupText
{
    // Keep the language choice local to this setup session.
    public bool Russian = CultureInfo.CurrentUICulture.TwoLetterISOLanguageName == "ru";

    public string this[string key]
    {
        get { return Messages[key][Russian ? 1 : 0]; }
    }

    static readonly Dictionary<string, string[]> Messages = new Dictionary<string, string[]> {
        { "Setup", new[] { "Koma Setup", "Установка Koma" } },
        { "Product", new[] { "View, play and edit your media", "Просмотр и редактирование медиафайлов" } },
        { "Install", new[] { "Install", "Установить" } },
        { "Upgrade", new[] { "Update", "Обновить" } },
        { "Restarting", new[] { "Koma will reopen after the update.", "После обновления Koma откроется снова." } },
        { "Reinstall", new[] { "Reinstall", "Переустановить" } },
        { "Uninstall", new[] { "Uninstall", "Удалить" } },
        { "Cancel", new[] { "Cancel", "Отмена" } },
        { "Close", new[] { "Close", "Закрыть" } },
        { "Finish", new[] { "Finish", "Готово" } },
        { "Open", new[] { "Open Koma", "Открыть Koma" } },
        { "Defaults", new[] { "Default apps", "Приложения по умолчанию" } },
        { "Configure", new[] { "Open Windows Default Apps after setup", "Открыть «Приложения по умолчанию» после установки" } },
        { "Consent", new[] { "Windows asks you to confirm each file type.", "В Windows нужно подтвердить выбор для каждого типа файлов." } },
        { "Desktop", new[] { "Add a desktop shortcut", "Создать ярлык на рабочем столе" } },
        { "Register", new[] { "Open with Koma", "Открывать в Koma" } },
        { "Images", new[] { "Images", "Изображения" } },
        { "Audio", new[] { "Audio", "Аудио" } },
        { "Video", new[] { "Video", "Видео" } },
        { "Advanced", new[] { "Advanced settings", "Дополнительные параметры" } },
        { "Location", new[] { "Installation folder", "Папка установки" } },
        { "Settings", new[] { "Open Koma settings on launch", "Показать настройки Koma при запуске" } },
        { "Updates", new[] {
            "By default, Koma installs verified updates when you close the app.",
            "По умолчанию Koma устанавливает проверенные обновления при выходе." } },
        { "Preserve", new[] { "Your settings and file associations will stay in place.", "Настройки и привязки типов файлов сохранятся." } },
        { "RemoveNote", new[] { "Your media files, history and settings will be kept.", "Ваши медиафайлы, история и настройки сохранятся." } },

        { "InstallTitle", new[] { "Install Koma", "Установка Koma" } },
        { "UpgradeTitle", new[] { "Update Koma", "Обновление Koma" } },
        { "ReinstallTitle", new[] { "Reinstall Koma", "Переустановка Koma" } },
        { "UninstallTitle", new[] { "Uninstall Koma", "Удаление Koma" } },
        { "Ready", new[] { "Koma is ready", "Всё готово" } },
        { "Removed", new[] { "Koma was uninstalled", "Приложение Koma удалено" } },
        { "Installed", new[] { "Koma {0} is installed.", "Установлена версия Koma {0}." } },
        { "DefaultNote", new[] { "Choose Koma as your default app in Windows Settings.", "Выберите Koma в параметрах Windows как приложение по умолчанию." } },

        { "Checking", new[] { "Checking system requirements…", "Проверка системных требований…" } },
        { "Verifying", new[] { "Verifying files…", "Проверка файлов…" } },
        { "Extracting", new[] { "Extracting files…", "Распаковка файлов…" } },
        { "Installing", new[] { "Installing Koma…", "Установка Koma…" } },
        { "Registering", new[] { "Registering file types…", "Регистрация типов файлов…" } },
        { "Finalizing", new[] { "Finishing up…", "Завершение…" } },
        { "Removing", new[] { "Removing Koma…", "Удаление Koma…" } },
        { "Recovering", new[] { "Restoring the previous installation…", "Восстановление предыдущей версии…" } },
        { "Cancelling", new[] { "Cancelling…", "Отмена операции…" } },
        { "Cancelled", new[] { "Setup cancelled", "Операция отменена" } },

        { "Failed", new[] { "Setup couldn’t finish", "Не удалось завершить операцию" } },
        { "Repair", new[] {
            "Check the installation folder and available disk space, then try again.",
            "Проверьте папку установки и свободное место на диске, затем повторите попытку." } },
        { "Running", new[] {
            "Save your work, wait for exports to finish and close all Koma windows. Then try again.",
            "Сохраните изменения, дождитесь окончания экспорта и закройте все окна Koma. Затем повторите попытку." } },
        { "Busy", new[] {
            "Another Koma setup is running. Wait for it to finish and try again.",
            "Установщик Koma уже запущен. Дождитесь его завершения и повторите попытку." } },
        { "Modified", new[] {
            "Some files are missing, changed or unexpected. Move personal files to a safe location and check the installation folder.",
            "В папке установки не хватает файлов или есть посторонние файлы. Сохраните личные файлы в другом месте и проверьте папку." } },
        { "RecoveryFailed", new[] {
            "Setup couldn’t fully restore Koma. Keep both installation folders, close Koma and run setup again.",
            "Не удалось полностью восстановить Koma. Сохраните обе папки установки, закройте Koma и снова запустите установщик." } },
        { "Downgrade", new[] { "A newer version of Koma is already installed.", "Уже установлена более новая версия Koma." } },
        { "MissingVC", new[] {
            "Install or repair Microsoft Visual C++ v14 Redistributable (x64), then try again.",
            "Установите или восстановите пакет Microsoft Visual C++ v14 (x64), затем повторите попытку." } },
        { "Microsoft", new[] { "Get Visual C++", "Скачать Visual C++" } },
        { "MissingWindows", new[] {
            "Koma requires Windows 10 x64 build 19041 or newer. Check Windows Update.",
            "Для Koma нужна Windows 10 x64 сборки 19041 или новее. Проверьте Центр обновления Windows." } },
        { "MissingNet", new[] {
            "Install or repair .NET Framework 4.8 or later through Windows Update.",
            "Установите или восстановите .NET Framework 4.8 или новее через Центр обновления Windows." } },
        { "MissingGraphics", new[] {
            "A graphics component is missing. Update your graphics driver through Windows Update or the manufacturer’s website.",
            "Не хватает графического компонента. Обновите драйвер видеокарты через Центр обновления Windows или с сайта производителя." } },
        { "MissingInstall", new[] { "Koma isn’t installed for this account.", "Для этой учётной записи Koma не установлена." } },
        { "Conflict", new[] {
            "A shortcut or file association is already in use. Check your Windows settings and try again.",
            "Ярлык или привязка файлов уже используются. Проверьте параметры Windows и повторите попытку." } },
        { "LaunchFailed", new[] { "Koma couldn’t start. Try opening it from the Start menu.", "Не удалось запустить Koma. Попробуйте открыть приложение через меню «Пуск»." } },
        { "DefaultsFailed", new[] {
            "Open Windows Settings, select Apps, then Default apps and choose Koma.",
            "В параметрах Windows откройте «Приложения» → «Приложения по умолчанию» и выберите Koma." } },
        { "Changed", new[] { "The installation changed. Review the current version and try again.",
            "Установленная версия изменилась. Проверьте её и повторите попытку." } },
        { "Retry", new[] { "Try again", "Повторить" } },
        { "Theme", new[] { "Theme", "Тема" } },
        { "Language", new[] { "Language", "Язык" } },
        { "Version", new[] { "Version", "Версия" } },
        { "License", new[] { "Koma · GPL-3.0-only", "Koma · GPL-3.0-only" } },
        { "Details", new[] { "Details", "Подробности" } }
    };
}
