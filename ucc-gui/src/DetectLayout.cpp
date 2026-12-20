// SPDX-License-Identifier: GPL-3.0-or-later
/*
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

#include "DetectLayout.hpp"
#include <QProcess>
#include <QDebug>
#include <QElapsedTimer>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QRegularExpression>
#include <QStandardPaths>
#include <QThread>
#include <algorithm>
#include <optional>

namespace ucc
{

// Helper function to normalize layout names to our supported formats
QString normalizeLayout(const QString &layout)
{
  QString lower = layout.toLower();

  if (lower == "tr" || lower == "turkish" || lower == "türkçe" || lower.contains("turk")) {
    return "tr";
  }
  if (lower == "fr" || lower == "french" || lower == "français" || lower.contains("franc")) {
    return "fr";
  }
  if (lower == "es" || lower == "spanish" || lower == "español" || lower.contains("span")) {
    return "es";
  }
  if (lower == "it" || lower == "italian" || lower == "italiano" || lower.contains("ital")) {
    return "it";
  }
  if (lower == "ar" || lower == "arabic" || lower == "العربية" || lower.contains("arab")) {
    return "ar";
  }
  if (lower == "de" || lower == "deutsch" || lower == "german" || lower.contains("deut")) {
    return "de";
  }
  if (lower == "us" || lower == "en" || lower == "english" || lower.contains("engl")) {
    return "us";
  }

  return lower;
}

QString detectKeyboardLayout()
{
  auto isInterrupted = []() -> bool {
    QThread *current = QThread::currentThread();
    return current && current->isInterruptionRequested();
  };

  auto extractPrimaryLayout = []( const QString &raw ) -> QString {
    for ( const QString &part : raw.split( ',', Qt::SkipEmptyParts ) )
    {
      const QString token = part.trimmed().section( '+', 0, 0 ).section( '(', 0, 0 ).trimmed();
      if ( !token.isEmpty() )
      {
        const QString normalized = normalizeLayout( token );
        if ( !normalized.isEmpty() )
          return normalized;
      }
    }
    return {};
  };

  if ( isInterrupted() )
    return {};

  // Fast env-var check avoids spawning any subprocess when XKB_DEFAULT_LAYOUT is provided.
  if ( QString xkbLayout = qgetenv( "XKB_DEFAULT_LAYOUT" ); !xkbLayout.isEmpty() )
  {
    QString normalized = extractPrimaryLayout( xkbLayout );
    if ( !normalized.isEmpty() )
    {
      qDebug() << "Detected layout from XKB_DEFAULT_LAYOUT:" << normalized;
      return normalized;
    }
  }

  QElapsedTimer budget;
  budget.start();
  static constexpr qint64 kTotalBudgetMs = 500;
  static constexpr qint64 kPerProcessMs = 250;

  static constexpr qint64 kPollSliceMs = 20;

  auto runBounded = [&]( const QString &program, const QStringList &args ) -> std::optional< QString > {
    if ( isInterrupted() )
      return std::nullopt;
    const qint64 remaining = kTotalBudgetMs - budget.elapsed();
    if ( remaining <= 0 )
      return std::nullopt;
    const QString exe = QStandardPaths::findExecutable( program );
    if ( exe.isEmpty() || isInterrupted() )
      return std::nullopt;

    QProcess process;
    process.start( exe, args );
    QElapsedTimer procTimer;
    procTimer.start();

    while ( process.state() == QProcess::Starting )
    {
      const qint64 left = std::min( kPerProcessMs - procTimer.elapsed(), kTotalBudgetMs - budget.elapsed() );
      if ( isInterrupted() || left <= 0 )
      {
        process.kill();
        process.waitForFinished( 50 );
        return std::nullopt;
      }
      if ( process.waitForStarted( static_cast< int >( std::min( kPollSliceMs, left ) ) ) )
        break;
    }
    if ( process.state() == QProcess::NotRunning && process.error() != QProcess::UnknownError )
      return std::nullopt;

    while ( process.state() != QProcess::NotRunning )
    {
      const qint64 left = std::min( kPerProcessMs - procTimer.elapsed(), kTotalBudgetMs - budget.elapsed() );
      if ( isInterrupted() || left <= 0 )
      {
        process.kill();
        process.waitForFinished( 50 );
        return std::nullopt;
      }
      if ( process.waitForFinished( static_cast< int >( std::min( kPollSliceMs, left ) ) ) )
        break;
    }
    if ( isInterrupted() )
      return std::nullopt;
    return QString::fromLocal8Bit( process.readAllStandardOutput() );
  };

  const QString desktop = qgetenv( "XDG_CURRENT_DESKTOP" ).toLower();
  const QString session = qgetenv( "DESKTOP_SESSION" ).toLower();
  const bool isKDE = desktop.contains( "kde" ) || session.contains( "kde" ) || !qgetenv( "KDE_SESSION_UID" ).isEmpty();
  const bool isGNOME = desktop.contains( "gnome" ) || session.contains( "gnome" );
  const bool isWayland = !qgetenv( "WAYLAND_DISPLAY" ).isEmpty();

  if ( isKDE )
  {
    if ( auto idxOut = runBounded(
           QStringLiteral( "dbus-send" ),
           { QStringLiteral( "--session" ), QStringLiteral( "--dest=org.kde.keyboard" ),
             QStringLiteral( "--print-reply" ), QStringLiteral( "/Layouts" ),
             QStringLiteral( "org.kde.KeyboardLayouts.getLayout" ) } ) )
    {
      uint currentIndex = 0;
      for ( const QString &line : idxOut->trimmed().split( '\n' ) )
      {
        if ( line.contains( "uint32" ) )
        {
          currentIndex = line.split( ' ' ).last().toUInt();
          break;
        }
      }
      if ( auto listOut = runBounded(
             QStringLiteral( "dbus-send" ),
             { QStringLiteral( "--session" ), QStringLiteral( "--dest=org.kde.keyboard" ),
               QStringLiteral( "--print-reply" ), QStringLiteral( "/Layouts" ),
               QStringLiteral( "org.kde.KeyboardLayouts.getLayoutsList" ) } ) )
      {
        QStringList layouts;
        int count = 0;
        for ( const QString &line : listOut->trimmed().split( '\n' ) )
        {
          if ( line.contains( "string \"" ) )
          {
            const QStringList parts = line.split( '"' );
            if ( parts.size() < 3 )
            {
              count++;
              continue;
            }
            QString value = parts.at( 1 );
            if ( count % 3 == 0 )
              layouts.append( value );
            count++;
          }
        }
        if ( currentIndex < static_cast< uint >( layouts.size() ) )
          return normalizeLayout( layouts.at( static_cast< int >( currentIndex ) ) );
      }
    }
  }
  else if ( isGNOME )
  {
    if ( auto output = runBounded(
           QStringLiteral( "gsettings" ),
           { QStringLiteral( "get" ), QStringLiteral( "org.gnome.desktop.input-sources" ),
             QStringLiteral( "sources" ) } ) )
    {
      // Parse GVariant list of tuples like [('xkb', 'us'), ('xkb', 'de+nodeadkeys')]
      static const QRegularExpression xkbRx( QStringLiteral( R"(\(\s*['"]xkb['"]\s*,\s*['"]([^'"]+)['"]\s*\))" ) );
      auto match = xkbRx.match( *output );
      if ( match.hasMatch() )
      {
        const QString normalized = extractPrimaryLayout( match.captured( 1 ) );
        if ( !normalized.isEmpty() )
          return normalized;
      }
      static const QRegularExpression anyRx( QStringLiteral( R"(\(\s*['"][^'"]+['"]\s*,\s*['"]([^'"]+)['"]\s*\))" ) );
      auto anyMatch = anyRx.match( *output );
      if ( anyMatch.hasMatch() )
      {
        const QString normalized = extractPrimaryLayout( anyMatch.captured( 1 ) );
        if ( !normalized.isEmpty() )
          return normalized;
      }
    }
  }

  if ( isInterrupted() )
    return {};

  if ( auto output = runBounded( QStringLiteral( "localectl" ), {} ) )
  {
    auto isPlaceholderValue = []( const QString &value ) -> bool {
      const QString lower = value.trimmed().toLower();
      return lower.isEmpty() || lower == QLatin1String( "n/a" ) ||
             lower == QLatin1String( "(unset)" ) || lower == QLatin1String( "none" );
    };

    QString x11Layout;
    QString vcKeymap;
    for ( const QString &line : output->split( '\n' ) )
    {
      if ( line.contains( QLatin1String( "X11 Layout:" ) ) )
      {
        const QString raw = line.section( ':', 1 ).trimmed();
        if ( !isPlaceholderValue( raw ) )
        {
          const QString normalized = extractPrimaryLayout( raw );
          if ( !isPlaceholderValue( normalized ) )
            x11Layout = normalized;
        }
      }
      else if ( line.contains( QLatin1String( "VC Keymap:" ) ) )
      {
        const QString raw = line.section( ':', 1 ).trimmed();
        if ( !isPlaceholderValue( raw ) )
        {
          QString base = raw.section( ',', 0, 0 ).trimmed().section( '-', 0, 0 ).trimmed();
          if ( base.compare( QLatin1String( "uk" ), Qt::CaseInsensitive ) == 0 )
            base = QStringLiteral( "gb" );
          const QString normalized = extractPrimaryLayout( base );
          if ( !isPlaceholderValue( normalized ) )
            vcKeymap = normalized;
        }
      }
    }
    if ( !x11Layout.isEmpty() )
      return x11Layout;
    if ( !vcKeymap.isEmpty() )
      return vcKeymap;
  }

  if ( isInterrupted() )
    return {};

  if ( auto output = runBounded( QStringLiteral( "setxkbmap" ), { QStringLiteral( "-query" ) } ) )
  {
    for ( const QString &line : output->split( '\n' ) )
    {
      if ( line.startsWith( "layout:" ) )
      {
        QString layout = line.split( ':' ).value( 1 ).trimmed();
        QString normalized = extractPrimaryLayout( layout );
        if ( !normalized.isEmpty() && ( !isWayland || normalized != "us" ) )
          return normalized;
      }
    }
  }

  if ( isInterrupted() )
    return {};

  if ( isWayland )
  {
    if ( auto output = runBounded(
           QStringLiteral( "swaymsg" ),
           { QStringLiteral( "-t" ), QStringLiteral( "get_inputs" ) } ) )
    {
      auto matchSwayLayoutName = []( const QString &rawName ) -> QString {
        const QString lower = rawName.trimmed().toLower();
        if ( lower.isEmpty() )
          return {};
        if ( lower.contains( QStringLiteral( "turkish" ) ) || lower.contains( QStringLiteral( "türkçe" ) ) || lower == QLatin1String( "tr" ) )
          return QStringLiteral( "tr" );
        if ( lower.contains( QStringLiteral( "french" ) ) || lower.contains( QStringLiteral( "français" ) ) || lower == QLatin1String( "fr" ) )
          return QStringLiteral( "fr" );
        if ( lower.contains( QStringLiteral( "spanish" ) ) || lower.contains( QStringLiteral( "español" ) ) || lower == QLatin1String( "es" ) )
          return QStringLiteral( "es" );
        if ( lower.contains( QStringLiteral( "italian" ) ) || lower.contains( QStringLiteral( "italiano" ) ) || lower == QLatin1String( "it" ) )
          return QStringLiteral( "it" );
        if ( lower.contains( QStringLiteral( "arabic" ) ) || lower.contains( QStringLiteral( "العربية" ) ) || lower == QLatin1String( "ar" ) )
          return QStringLiteral( "ar" );
        if ( lower.contains( QStringLiteral( "german" ) ) || lower.contains( QStringLiteral( "deutsch" ) ) || lower == QLatin1String( "de" ) )
          return QStringLiteral( "de" );
        if ( lower.contains( QStringLiteral( "english" ) ) || lower == QLatin1String( "us" ) || lower == QLatin1String( "en" ) )
          return QStringLiteral( "us" );
        return {};
      };

      QJsonParseError parseErr;
      const QJsonDocument doc = QJsonDocument::fromJson( output->toUtf8(), &parseErr );
      if ( parseErr.error == QJsonParseError::NoError && doc.isArray() )
      {
        for ( const QJsonValue &entry : doc.array() )
        {
          const QJsonObject obj = entry.toObject();
          if ( obj.value( QStringLiteral( "type" ) ).toString() != QLatin1String( "keyboard" ) )
            continue;
          const QString matched = matchSwayLayoutName(
            obj.value( QStringLiteral( "xkb_active_layout_name" ) ).toString() );
          if ( !matched.isEmpty() )
            return matched;
        }
      }
    }
  }

  if ( isInterrupted() )
    return {};

  if ( QString lang = qgetenv( "LANG" ); !lang.isEmpty() )
  {
    const QString base = lang.section( '.', 0, 0 ).section( '@', 0, 0 ).trimmed();
    const QString upper = base.toUpper();
    if ( !base.isEmpty() && upper != QLatin1String( "C" ) && upper != QLatin1String( "POSIX" ) )
    {
      const QString langCode = base.section( '_', 0, 0 ).section( '-', 0, 0 ).trimmed();
      if ( QString normalizedLang = normalizeLayout( langCode ); !normalizedLang.isEmpty() && normalizedLang != "us" )
        return normalizedLang;
    }
  }

  return "us";
}

}
