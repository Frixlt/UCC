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

#include "ProfileManager.hpp"
#include "AsyncRead.hpp"
#include <QDebug>
#include <QPointer>
#include <QJsonDocument>
#include <QJsonArray>
#include <QJsonObject>
#include <cmath>
#include <limits>

namespace ucc
{

namespace
{
QStringList extractProfileNames( const QJsonArray &arr )
{
  QStringList names;
  names.reserve( arr.size() );
  for ( const auto &val : arr )
  {
    if ( !val.isObject() ) continue;
    const QString name = val.toObject().value( QStringLiteral( "name" ) ).toString();
    if ( !name.isEmpty() )
      names.append( name );
  }
  return names;
}

bool parseNamedJsonArray( const QByteArray &raw, QJsonArray &outData, QStringList *outNames = nullptr )
{
  QJsonParseError parseErr;
  const QJsonDocument doc = QJsonDocument::fromJson( raw, &parseErr );
  if ( parseErr.error != QJsonParseError::NoError || !doc.isArray() )
    return false;
  outData = doc.array();
  if ( outNames )
    *outNames = extractProfileNames( outData );
  return true;
}

QString extractSubProfileJson( const QJsonArray &entries, const QString &id, bool trimString, bool *found = nullptr )
{
  for ( const auto &v : entries )
  {
    if ( !v.isObject() ) continue;
    const QJsonObject o = v.toObject();
    if ( o.value( QStringLiteral( "id" ) ).toString() != id ) continue;
    if ( found ) *found = true;
    const QJsonValue jv = o.value( QStringLiteral( "json" ) );
    if ( jv.isObject() )
      return QString::fromUtf8( QJsonDocument( jv.toObject() ).toJson( QJsonDocument::Compact ) );
    if ( jv.isArray() )
      return QString::fromUtf8( QJsonDocument( jv.toArray() ).toJson( QJsonDocument::Compact ) );
    if ( jv.isString() )
    {
      const QString s = trimString ? jv.toString().trimmed() : jv.toString();
      if ( !s.trimmed().isEmpty() ) return s;
    }
    break;
  }
  return QString();
}
} // namespace

// Construction

ProfileManager::ProfileManager( UccdClient *client, QObject *parent, bool deferInitialLoad )
  : QObject( parent )
  , m_ownedClient( client ? nullptr : std::make_unique< UccdClient >( nullptr ) )
  , m_client( client ? client : m_ownedClient.get() )
{
  m_connected = m_client->isConnected();

  // Always wire daemon signals - they won't fire while disconnected but will
  // start arriving as soon as uccd appears (see connectionStatusChanged below).
  connect( m_client, &UccdClient::profileChanged,
           this, [this]( const QString &profileId,
                         const QString &keyboardProfileId,
                         const QString &fanProfileId ) {
    onProfileChanged( profileId.toStdString(),
                      keyboardProfileId.toStdString(),
                      fanProfileId.toStdString() );
  } );
  connect( m_client, &UccdClient::powerStateChanged,
           this, [this]( const QString &state ) {
    onPowerStateChanged( state );
  } );

  // Re-init when uccd appears, disappears, or restarts quickly (owner change)
  connect( m_client, &UccdClient::connectionStatusChanged,
           this, [this]( bool connected ) {
    ++m_activeProfileRequestSeq;
    ++m_profileMutationSeq;
    ++m_stateMapSeq;
    ++m_customProfilesGen;
    ++m_customFanProfilesGen;
    ++m_customKeyboardProfilesGen;
    ++m_refreshGen;
    m_builtinFanProfileCache.clear();
    m_activeProfileSnapshot = QJsonObject();
    m_activeProfileSnapshotId.clear();
    m_activeAutoControlWC.reset();
    m_pendingUnknownProfileId.clear();
    m_connected = connected;
    if ( connected )
    {
      qInfo() << "[ProfileManager] uccd connected/restarted — reloading data";
      refreshAsync( true );
    }
  } );

  if ( !deferInitialLoad && m_connected )
  {
    // Fetch hardware power limits immediately
    m_hardwarePowerLimits = m_client->getODMPowerLimits().value_or( std::vector< int >() );

    // Fetch built-in and custom profiles from daemon
    loadBuiltinFanProfiles();
    loadCustomFanProfilesFromSettings();
    loadCustomProfilesFromSettings();
    loadCustomKeyboardProfilesFromSettings();
  }
}

// Refresh / update

void ProfileManager::refresh( bool reloadSettings )
{
  if ( m_connected && reloadSettings )
  {
    loadBuiltinFanProfiles();
    loadCustomFanProfilesFromSettings();
    loadCustomProfilesFromSettings();
    loadCustomKeyboardProfilesFromSettings();
  }
  updateProfiles( true );
}

void ProfileManager::refreshAsync( bool reloadSettings )
{
  const quint64 gen = ++m_refreshGen;
  if ( !m_connected || !m_client || !m_client->isConnected() )
    return;

  QStringList methods;
  if ( reloadSettings )
  {
    methods << QStringLiteral( "ODMPowerLimitsJSON" )
            << QStringLiteral( "GetFanProfileNames" )
            << QStringLiteral( "GetCustomFanProfilesJSON" )
            << QStringLiteral( "GetCustomProfilesJSON" )
            << QStringLiteral( "GetSettingsJSON" )
            << QStringLiteral( "GetCustomKeyboardProfilesJSON" );
  }
  if ( reloadSettings || m_defaultProfilesData.isEmpty() )
    methods << QStringLiteral( "GetDefaultProfilesJSON" );
  methods << QStringLiteral( "GetPowerState" )
          << QStringLiteral( "GetActiveProfileJSON" );

  const quint64 customProfilesGen = reloadSettings ? ++m_customProfilesGen : m_customProfilesGen;
  const quint64 customFanGen = reloadSettings ? ++m_customFanProfilesGen : m_customFanProfilesGen;
  const quint64 customKbGen = reloadSettings ? ++m_customKeyboardProfilesGen : m_customKeyboardProfilesGen;
  const quint64 mutationSeq = m_profileMutationSeq;
  const quint64 stateSeq = m_stateMapSeq;
  const quint64 activeSeq = m_activeProfileRequestSeq;

  if ( reloadSettings )
  {
    ++m_inFlightCustomProfilesReloads;
    ++m_inFlightFullRefreshes;
  }

  QPointer< ProfileManager > self( this );
  readUccdBatch( this, methods,
    [this, self, gen, reloadSettings, customProfilesGen, customFanGen, customKbGen, mutationSeq, stateSeq, activeSeq]( const QVariantMap &data ) {
      if ( !self )
        return;
      if ( reloadSettings )
      {
        if ( m_inFlightCustomProfilesReloads > 0 )
          --m_inFlightCustomProfilesReloads;
        if ( m_inFlightFullRefreshes > 0 )
          --m_inFlightFullRefreshes;
      }
      if ( gen != m_refreshGen || !m_connected || !m_client || !m_client->isConnected() )
      {
        if ( reloadSettings && m_inFlightFullRefreshes == 0 )
          drainPendingUnknownProfile();
        return;
      }

      if ( reloadSettings )
      {
        if ( data.contains( QStringLiteral( "ODMPowerLimitsJSON" ) ) )
        {
          const QJsonDocument doc = QJsonDocument::fromJson(
            data.value( QStringLiteral( "ODMPowerLimitsJSON" ) ).toString().toUtf8() );
          if ( doc.isArray() )
          {
            std::vector< int > limits;
            for ( const QJsonValue &value : doc.array() )
            {
              if ( value.isObject() )
              {
                const QJsonObject obj = value.toObject();
                if ( obj.contains( QStringLiteral( "max" ) ) && obj[QStringLiteral( "max" )].isDouble() )
                {
                  const double d = obj[QStringLiteral( "max" )].toDouble();
                  if ( std::isfinite( d ) && std::trunc( d ) == d
                       && d >= static_cast< double >( std::numeric_limits< int >::min() )
                       && d <= static_cast< double >( std::numeric_limits< int >::max() ) )
                  {
                    limits.push_back( static_cast< int >( d ) );
                  }
                }
              }
            }
            m_hardwarePowerLimits = std::move( limits );
          }
        }

        if ( data.contains( QStringLiteral( "GetFanProfileNames" ) ) )
        {
          m_builtinFanProfileCache.clear();
          parseNamedJsonArray(
            data.value( QStringLiteral( "GetFanProfileNames" ) ).toString().toUtf8(),
            m_builtinFanProfilesData );
        }

        if ( customFanGen == m_customFanProfilesGen && data.contains( QStringLiteral( "GetCustomFanProfilesJSON" ) ) )
        {
          parseNamedJsonArray(
            data.value( QStringLiteral( "GetCustomFanProfilesJSON" ) ).toString().toUtf8(),
            m_customFanProfilesData );
        }

        if ( customProfilesGen == m_customProfilesGen && mutationSeq == m_profileMutationSeq
             && data.contains( QStringLiteral( "GetCustomProfilesJSON" ) ) )
        {
          parseNamedJsonArray(
            data.value( QStringLiteral( "GetCustomProfilesJSON" ) ).toString().toUtf8(),
            m_customProfilesData );
        }

        if ( stateSeq == m_stateMapSeq && data.contains( QStringLiteral( "GetSettingsJSON" ) ) )
        {
          QJsonParseError parseErr;
          const QJsonDocument doc = QJsonDocument::fromJson(
            data.value( QStringLiteral( "GetSettingsJSON" ) ).toString().toUtf8(), &parseErr );
          if ( parseErr.error == QJsonParseError::NoError && doc.isObject() )
          {
            const QJsonObject settingsObj = doc.object();
            const QJsonValue sm = settingsObj.value( QStringLiteral( "stateMap" ) );
            if ( sm.isObject() )
              m_stateMap = sm.toObject();
            m_keyboardLayout = settingsObj.value( QStringLiteral( "keyboardLayout" ) ).toString();
          }
        }

        if ( customKbGen == m_customKeyboardProfilesGen && data.contains( QStringLiteral( "GetCustomKeyboardProfilesJSON" ) ) )
        {
          parseNamedJsonArray(
            data.value( QStringLiteral( "GetCustomKeyboardProfilesJSON" ) ).toString().toUtf8(),
            m_customKeyboardProfilesData, &m_customKeyboardProfiles );
          emit customKeyboardProfilesChanged();
        }
      }

      if ( ( reloadSettings || m_defaultProfilesData.isEmpty() ) && data.contains( QStringLiteral( "GetDefaultProfilesJSON" ) ) )
      {
        parseNamedJsonArray(
          data.value( QStringLiteral( "GetDefaultProfilesJSON" ) ).toString().toUtf8(),
          m_defaultProfilesData );
      }

      const bool hasPowerState = data.contains( QStringLiteral( "GetPowerState" ) );
      const QString powerStateStr = hasPowerState
        ? data.value( QStringLiteral( "GetPowerState" ) ).toString()
        : QString();
      const bool hasActiveProfileJson = data.contains( QStringLiteral( "GetActiveProfileJSON" ) );
      const QString activeProfileJsonStr = hasActiveProfileJson
        ? data.value( QStringLiteral( "GetActiveProfileJSON" ) ).toString()
        : QString();

      auto finishRefresh = [this, self, gen, activeSeq, hasPowerState, powerStateStr, hasActiveProfileJson, activeProfileJsonStr]() {
        if ( !self )
          return;
        if ( gen != m_refreshGen || !m_connected || !m_client || !m_client->isConnected() )
        {
          drainPendingUnknownProfile();
          return;
        }
        updateAllProfiles();
        if ( activeSeq == m_activeProfileRequestSeq )
        {
          bool emitActiveChanged = false;
          const QString prevKbId = m_activeKeyboardProfileId;
          const QString prevFpId = m_activeFanProfileId;

          if ( hasPowerState && !powerStateStr.isEmpty() && powerStateStr != m_powerState )
            m_powerState = powerStateStr;

          bool activeProfileResolved = false;
          if ( !m_powerState.isEmpty() )
          {
            if ( QString mapped = resolveStateMapToProfileId( m_powerState ); !mapped.isEmpty() )
            {
              activeProfileResolved = true;
              if ( m_activeProfileId != mapped )
              {
                m_activeProfileId = mapped;
                m_activeKeyboardProfileId.clear();
                m_activeFanProfileId.clear();
                m_activeProfileSnapshot = QJsonObject();
                m_activeProfileSnapshotId.clear();
                emitActiveChanged = true;
              }
            }
          }

          m_activeAutoControlWC.reset();
          if ( hasActiveProfileJson )
          {
            QJsonParseError parseErr;
            const QJsonDocument doc = QJsonDocument::fromJson( activeProfileJsonStr.toUtf8(), &parseErr );
            if ( parseErr.error == QJsonParseError::NoError && doc.isObject() )
            {
              const QJsonObject obj = doc.object();
              const QString id = obj[QStringLiteral( "id" )].toString();
              if ( !activeProfileResolved )
              {
                if ( !id.isEmpty() && m_activeProfileId != id )
                {
                  m_activeProfileId = id;
                  m_activeKeyboardProfileId.clear();
                  m_activeFanProfileId.clear();
                  m_activeProfileSnapshot = QJsonObject();
                  m_activeProfileSnapshotId.clear();
                  emitActiveChanged = true;
                }
              }
              m_activeProfileSnapshot = obj;
              m_activeProfileSnapshotId = !id.isEmpty() ? id : m_activeProfileId;

              m_activeKeyboardProfileId = obj[QStringLiteral( "selectedKeyboardProfile" )].toString();

              const auto fanObj = obj[QStringLiteral( "fan" )].toObject();
              if ( fanObj.contains( QStringLiteral( "autoControlWC" ) ) )
                m_activeAutoControlWC = fanObj[QStringLiteral( "autoControlWC" )].toBool( true );
              else
                m_activeAutoControlWC.reset();

              m_activeFanProfileId = fanObj[QStringLiteral( "fanProfile" )].toString();
            }
          }

          if ( emitActiveChanged )
            emit activeProfileChanged();
          if ( m_activeKeyboardProfileId != prevKbId )
            emit activeKeyboardProfileChanged( m_activeKeyboardProfileId );
          if ( m_activeFanProfileId != prevFpId )
            emit activeFanProfileChanged( m_activeFanProfileId );
        }
        updateActiveProfileIndex();
        emit refreshCompleted();
        drainPendingUnknownProfile();
      };

      if ( reloadSettings )
        prefetchBuiltinFanProfilesAsync( gen, std::move( finishRefresh ) );
      else
        finishRefresh();
    } );
}

void ProfileManager::drainPendingUnknownProfile()
{
  if ( m_inFlightFullRefreshes != 0 || m_pendingUnknownProfileId.isEmpty()
       || !m_connected || !m_client || !m_client->isConnected() )
    return;
  const QString pendingId = std::exchange( m_pendingUnknownProfileId, QString() );
  if ( pendingId == m_activeProfileId && !profileObjectById( pendingId ).has_value() )
  {
    QPointer< ProfileManager > self( this );
    reloadCustomProfilesAsync( [this, self, pendingId]() {
      if ( !self || m_activeProfileId != pendingId )
        return;
      updateActiveProfileIndex();
      emit activeProfileChanged();
    } );
  }
}

void ProfileManager::updateProfiles( bool forceRefresh )
{
  // Fetch default profiles if not already loaded
  if ( m_defaultProfilesData.isEmpty() )
  {
    try {
      if ( auto json = m_client->getDefaultProfilesJSON() )
      {
        parseNamedJsonArray(
          QByteArray::fromRawData( json->data(), static_cast< qsizetype >( json->size() ) ),
          m_defaultProfilesData );
      }
    } catch ( const std::exception &e ) {
      qWarning() << "Failed to get default profiles:" << e.what();
    }
  }

  // Ensure combined list is up-to-date
  updateAllProfiles();

  // Query daemon for current power state
  if ( forceRefresh || m_powerState.isEmpty() )
  {
    try {
      if ( auto state = m_client->getPowerState() )
      {
        const QString newState = QString::fromStdString( *state );
        if ( newState != m_powerState )
        {
          m_powerState = newState;
        }
      }
    } catch ( const std::exception &e ) {
      qWarning() << "Failed to get power state:" << e.what();
    }
  }

  // Resolve the active profile for the current power state from the stateMap.
  // This is the authoritative source: if the user set a built-in profile via
  // SetStateMap, the stateMap reflects that - whereas the daemon's
  // GetActiveProfileJSON only reports the *running* profile which may differ.
  const QString prevKbId = m_activeKeyboardProfileId;
  const QString prevFpId = m_activeFanProfileId;

  bool activeProfileResolved = !forceRefresh && !m_activeProfileId.isEmpty();
  bool emitActiveChanged = false;
  if ( !activeProfileResolved && !m_powerState.isEmpty() )
  {
    if ( QString mapped = resolveStateMapToProfileId( m_powerState ); !mapped.isEmpty() )
    {
      activeProfileResolved = true;
      if ( m_activeProfileId != mapped )
      {
        m_activeProfileId = mapped;
        m_activeKeyboardProfileId.clear();
        m_activeFanProfileId.clear();
        m_activeProfileSnapshot = QJsonObject();
        m_activeProfileSnapshotId.clear();
        emitActiveChanged = true;
      }
    }
  }

  // Query the daemon's live active profile once: used both as fallback for
  // m_activeProfileId (when stateMap has no mapping) and to learn the current
  // keyboard/fan sub-profile IDs (which a remote client like the tray may change).
  m_activeAutoControlWC.reset();
  try
  {
    if ( auto json = m_client->getActiveProfileJSON() )
    {
      QJsonParseError parseErr;
      const QJsonDocument doc = QJsonDocument::fromJson(
        QByteArray::fromRawData( json->data(), static_cast< qsizetype >( json->size() ) ), &parseErr );
      if ( parseErr.error == QJsonParseError::NoError && doc.isObject() )
      {
        const QJsonObject obj = doc.object();
        const QString id = obj["id"].toString();

        if ( !activeProfileResolved )
        {
          if ( !id.isEmpty() && m_activeProfileId != id )
          {
            m_activeProfileId = id;
            m_activeKeyboardProfileId.clear();
            m_activeFanProfileId.clear();
            m_activeProfileSnapshot = QJsonObject();
            m_activeProfileSnapshotId.clear();
            emitActiveChanged = true;
          }
        }
        m_activeProfileSnapshot = obj;
        m_activeProfileSnapshotId = !id.isEmpty() ? id : m_activeProfileId;

        // Keyboard profile ID (update even when cleared to "")
        m_activeKeyboardProfileId = obj[ "selectedKeyboardProfile" ].toString();

        // Fan profile ID (update even when cleared to "")
        const auto fanObj = obj[ "fan" ].toObject();
        if ( fanObj.contains( QStringLiteral( "autoControlWC" ) ) )
          m_activeAutoControlWC = fanObj[ QStringLiteral( "autoControlWC" ) ].toBool( true );
        else
          m_activeAutoControlWC.reset();
        m_activeFanProfileId = fanObj[ "fanProfile" ].toString();
      }
    }
  }
  catch ( const std::exception &e )
  {
    qWarning() << "Failed to get active profile:" << e.what();
  }
  catch ( ... ) {}

  const bool emitKbChanged = ( m_activeKeyboardProfileId != prevKbId );
  const bool emitFpChanged = ( m_activeFanProfileId != prevFpId );
  if ( emitActiveChanged )
    emit activeProfileChanged();
  if ( emitKbChanged )
    emit activeKeyboardProfileChanged( m_activeKeyboardProfileId );
  if ( emitFpChanged )
    emit activeFanProfileChanged( m_activeFanProfileId );

  updateActiveProfileIndex();
}

// Active profile name (for display)

QString ProfileManager::activeProfileName() const
{
  return profileNameById( m_activeProfileId );
}

// ID <-> name helpers

QString ProfileManager::profileNameById( const QString &profileId ) const
{
  if ( profileId.isEmpty() ) return QString();

  // Search custom profiles first (they take precedence)
  for ( const auto &p : m_customProfilesData )
  {
    if ( !p.isObject() ) continue;
    const QJsonObject obj = p.toObject();
    if ( obj["id"].toString() == profileId )
      return obj["name"].toString();
  }
  for ( const auto &p : m_defaultProfilesData )
  {
    if ( !p.isObject() ) continue;
    const QJsonObject obj = p.toObject();
    if ( obj["id"].toString() == profileId )
      return obj["name"].toString();
  }
  return QString();
}

// Set active profile by ID

void ProfileManager::setActiveProfile( const QString &profileId )
{
  // Check if this is a custom profile
  bool isCustom = false;
  QString profileData;
  for ( const auto &profile : m_customProfilesData )
  {
    QJsonObject obj = profile.toObject();
    if ( obj.value( "id" ).toString() == profileId )
    {
      isCustom = true;
      profileData = QJsonDocument( obj ).toJson( QJsonDocument::Compact );
      break;
    }
  }

  const quint64 seq = ++m_activeProfileRequestSeq;
  auto finish = [this, profileId, seq]( bool success, const QString &errMsg ) {
    if ( seq != m_activeProfileRequestSeq )
      return;

    if ( success )
    {
      if ( m_activeProfileId != profileId )
      {
        m_activeProfileId = profileId;
        m_activeProfileSnapshot = QJsonObject();
        m_activeProfileSnapshotId.clear();
        m_activeKeyboardProfileId.clear();
        m_activeFanProfileId.clear();
        m_activeAutoControlWC.reset();
        m_pendingUnknownProfileId.clear();
        emit activeProfileChanged();
      }
      updateAllProfiles();
      updateActiveProfileIndex();
    }
    else
    {
      updateAllProfiles();
      updateActiveProfileIndex();
      emit error( errMsg.isEmpty()
        ? QString( "Failed to activate profile: " + profileId )
        : QString( "Failed to activate profile %1: %2" ).arg( profileId, errMsg ) );
    }
  };

  if ( isCustom && !profileData.isEmpty() )
  {
    m_client->applyProfileAsync( profileData.toStdString(), this, std::move( finish ) );
  }
  else
  {
    m_client->setActiveProfileAsync( profileId.toStdString(), this, std::move( finish ) );
  }
}

// Save / delete / create profiles

bool ProfileManager::saveProfile( const QString &profileJSON )
{
  QJsonDocument doc = QJsonDocument::fromJson( profileJSON.toUtf8() );
  if ( !doc.isObject() )
  {
    emit error( "Invalid profile JSON" );
    return false;
  }

  QJsonObject profileObj = doc.object();
  QString profileId = profileObj.value( "id" ).toString();
  QString profileName = profileObj.value( "name" ).toString();

  if ( profileId.isEmpty() || profileName.isEmpty() )
  {
    emit error( "Profile missing id or name" );
    return false;
  }

  if ( !m_connected || !m_client->saveCustomProfile( profileJSON.toStdString() ) )
  {
    emit error( "Failed to save profile via uccd" );
    return false;
  }

  ++m_profileMutationSeq;
  loadCustomProfilesFromSettings();
  updateAllProfiles();
  updateActiveProfileIndex();
  qDebug() << "Profile saved:" << profileName;
  return true;
}

void ProfileManager::saveProfileAsync( const QString &profileJSON,
                                       QObject *context,
                                       std::function< void( bool, const QString & ) > callback )
{
  QJsonDocument doc = QJsonDocument::fromJson( profileJSON.toUtf8() );
  if ( !doc.isObject() )
  {
    emit error( "Invalid profile JSON" );
    if ( callback ) callback( false, QStringLiteral( "Invalid profile JSON" ) );
    return;
  }

  QJsonObject profileObj = doc.object();
  QString profileId = profileObj.value( "id" ).toString();
  QString profileName = profileObj.value( "name" ).toString();

  if ( profileId.isEmpty() || profileName.isEmpty() )
  {
    emit error( "Profile missing id or name" );
    if ( callback ) callback( false, QStringLiteral( "Profile missing id or name" ) );
    return;
  }

  if ( !m_connected || !m_client )
  {
    emit error( "Failed to save profile via uccd" );
    if ( callback ) callback( false, QStringLiteral( "UCC daemon is unavailable" ) );
    return;
  }

  const quint64 mutationSeq = ++m_profileMutationSeq;
  ++m_inFlightProfileMutations;
  QPointer< ProfileManager > self( this );
  QPointer< QObject > ctxGuard( context );
  const bool hasCtx = ( context != nullptr );
  m_client->saveCustomProfileAsync( profileJSON.toStdString(), this,
    [this, self, ctxGuard, hasCtx, mutationSeq, profileId, profileName, profileObj, cb = std::move( callback )]( bool ok, const QString &err ) {
      if ( !self )
        return;
      const bool canPatchLocally =
        ( m_inFlightProfileMutations == 1 &&
          mutationSeq == m_profileMutationSeq &&
          m_inFlightCustomProfilesReloads == 0 );
      if ( m_inFlightProfileMutations > 0 )
        --m_inFlightProfileMutations;
      if ( !ok )
      {
        emit error( err.isEmpty() ? QStringLiteral( "Failed to save profile via uccd" ) : err );
        if ( ( !hasCtx || ctxGuard ) && cb )
          cb( false, err );
        return;
      }
      if ( !canPatchLocally )
      {
        // Another mutation or reload overlapped — resync from daemon instead of applying a local patch.
        reloadCustomProfilesAsync( [self, ctxGuard, hasCtx, cb]() {
          if ( !self )
            return;
          if ( ( !hasCtx || ctxGuard ) && cb )
            cb( true, QString() );
        } );
        return;
      }
      // Update in-memory custom profiles cache immediately (no blocking D-Bus round-trip)
      bool replaced = false;
      for ( int i = 0; i < m_customProfilesData.size(); ++i )
      {
        if ( m_customProfilesData.at( i ).toObject().value( "id" ).toString() == profileId )
        {
          m_customProfilesData.replace( i, profileObj );
          replaced = true;
          break;
        }
      }
      if ( !replaced )
        m_customProfilesData.append( profileObj );
      ++m_customProfilesGen;
      updateAllProfiles();
      updateActiveProfileIndex();
      qDebug() << "Profile saved:" << profileName;
      if ( ( !hasCtx || ctxGuard ) && cb )
        cb( true, QString() );
    } );
}

void ProfileManager::deleteProfile( const QString &profileId )
{
  if ( !m_connected || !m_client->deleteCustomProfile( profileId.toStdString() ) )
  {
    emit error( "Failed to delete profile via uccd: " + profileId );
    return;
  }

  ++m_profileMutationSeq;
  loadCustomProfilesFromSettings();
  updateAllProfiles();
  updateActiveProfileIndex();
  qDebug() << "Profile deleted:" << profileId;
}

// Profile details

std::optional< QJsonObject > ProfileManager::profileObjectById( const QString &profileId ) const
{
  // Search in custom profiles first
  for ( const auto &profile : m_customProfilesData )
  {
    if ( !profile.isObject() ) continue;
    const QJsonObject obj = profile.toObject();
    if ( obj["id"].toString() == profileId )
      return obj;
  }
  // Then default profiles
  for ( const auto &profile : m_defaultProfilesData )
  {
    if ( !profile.isObject() ) continue;
    const QJsonObject obj = profile.toObject();
    if ( obj["id"].toString() == profileId )
      return obj;
  }
  return std::nullopt;
}

std::optional< QJsonObject > ProfileManager::activeProfileSnapshot( const QString &profileId ) const
{
  if ( m_activeProfileSnapshot.isEmpty() )
    return std::nullopt;
  if ( !profileId.isEmpty() && m_activeProfileSnapshotId != profileId )
    return std::nullopt;
  return m_activeProfileSnapshot;
}

// Profile changed signal (from daemon)

void ProfileManager::onProfileChanged( const std::string &profileId,
                                       const std::string &keyboardProfileId,
                                       const std::string &fanProfileId )
{
  const quint64 seq = ++m_activeProfileRequestSeq;
  const QString qId = QString::fromStdString( profileId );

  const bool activeIdChanged = !qId.isEmpty() && m_activeProfileId != qId;
  if ( activeIdChanged )
  {
    m_activeProfileId = qId;
    m_activeProfileSnapshot = QJsonObject();
    m_activeProfileSnapshotId.clear();
    m_activeAutoControlWC.reset();
    qDebug() << "Active profile updated from signal:" << qId;
  }

  // Update sub-profile IDs BEFORE emitting activeProfileChanged() so MainWindow's
  // activeProfileChanged slot reads the new profile's live sub-profiles instead of stale ones.
  const QString kbId = QString::fromStdString( keyboardProfileId );
  const bool kbChanged = ( kbId != m_activeKeyboardProfileId );
  if ( kbChanged )
  {
    m_activeKeyboardProfileId = kbId;
    qDebug() << "Active keyboard profile updated from signal:" << kbId;
  }

  const QString fpId = QString::fromStdString( fanProfileId );
  const bool fpChanged = ( fpId != m_activeFanProfileId );
  if ( fpChanged )
  {
    m_activeFanProfileId = fpId;
    qDebug() << "Active fan profile updated from signal:" << fpId;
  }

  const bool needsFullRefresh = m_defaultProfilesData.isEmpty();
  if ( needsFullRefresh )
  {
    if ( m_inFlightFullRefreshes == 0 )
      refreshAsync( true );
  }
  else
    updateActiveProfileIndex();

  if ( activeIdChanged )
    emit activeProfileChanged();

  if ( !qId.isEmpty() && !profileObjectById( qId ).has_value() )
  {
    if ( needsFullRefresh || m_inFlightFullRefreshes > 0 )
    {
      m_pendingUnknownProfileId = qId;
    }
    else
    {
      m_pendingUnknownProfileId.clear();
      QPointer< ProfileManager > self( this );
      reloadCustomProfilesAsync( [this, self, qId]() {
        if ( !self || m_activeProfileId != qId )
          return;
        updateActiveProfileIndex();
        emit activeProfileChanged();
      } );
    }
  }
  else if ( !qId.isEmpty() )
  {
    m_pendingUnknownProfileId.clear();
  }

  // Propagate keyboard / fan sub-profile changes regardless of whether the
  // top-level profile ID changed. Clients that only care about sub-profiles
  // (e.g. keyboard editor combo) listen to these dedicated signals.
  if ( kbChanged )
    emit activeKeyboardProfileChanged( kbId );

  if ( fpChanged )
    emit activeFanProfileChanged( fpId );

  if ( m_client && m_client->isConnected() )
  {
    QPointer< ProfileManager > self( this );
    readUccdAsync( this, QStringLiteral( "GetActiveProfileJSON" ), {},
      [this, self, seq]( std::optional< QVariant > val ) {
        if ( !self || seq != m_activeProfileRequestSeq || !m_connected || !m_client || !m_client->isConnected() || !val )
          return;
        QJsonParseError parseErr;
        const QJsonDocument doc = QJsonDocument::fromJson( val->toString().toUtf8(), &parseErr );
        if ( parseErr.error == QJsonParseError::NoError && doc.isObject() )
        {
          const QJsonObject obj = doc.object();
          const QString id = obj[QStringLiteral( "id" )].toString();
          m_activeProfileSnapshot = obj;
          m_activeProfileSnapshotId = !id.isEmpty() ? id : m_activeProfileId;
          const auto fanObj = obj[QStringLiteral( "fan" )].toObject();
          if ( fanObj.contains( QStringLiteral( "autoControlWC" ) ) )
            m_activeAutoControlWC = fanObj[QStringLiteral( "autoControlWC" )].toBool( true );
        }
      } );
  }
}

void ProfileManager::onPowerStateChanged( const QString &state )
{
  qDebug() << "Power state changed:" << state;

  m_powerState = state;

  // Resolve the mapped profile ID for display purposes only.
  // The daemon is responsible for applying the correct profile.
  QString desiredProfileId = resolveStateMapToProfileId( state );
  if ( desiredProfileId.isEmpty() )
  {
    qDebug() << "No profile mapped for state:" << state;
    return;
  }

  if ( m_activeProfileId != desiredProfileId )
  {
    ++m_activeProfileRequestSeq;
    m_activeProfileId = desiredProfileId;
    m_activeProfileSnapshot = QJsonObject();
    m_activeProfileSnapshotId.clear();
    m_activeKeyboardProfileId.clear();
    m_activeFanProfileId.clear();
    m_activeAutoControlWC.reset();
    m_pendingUnknownProfileId.clear();
    emit activeProfileChanged();
    updateAllProfiles();
    updateActiveProfileIndex();
  }
}

// Profile list management

void ProfileManager::updateAllProfiles()
{
  QStringList newAllProfiles;
  QStringList newAllProfileIds;
  const qsizetype total = m_defaultProfilesData.size() + m_customProfilesData.size();
  newAllProfiles.reserve( total );
  newAllProfileIds.reserve( total );

  auto appendFrom = [&]( const QJsonArray &arr ) {
    for ( const auto &p : arr )
    {
      if ( !p.isObject() ) continue;
      const QJsonObject obj = p.toObject();
      newAllProfiles.append( obj["name"].toString() );
      newAllProfileIds.append( obj["id"].toString() );
    }
  };
  appendFrom( m_defaultProfilesData );
  appendFrom( m_customProfilesData );

  if ( m_allProfiles != newAllProfiles || m_allProfileIds != newAllProfileIds )
  {
    const int prevActiveIdx = m_activeProfileIndex;
    m_allProfiles = std::move( newAllProfiles );
    m_allProfileIds = std::move( newAllProfileIds );
    const int newActiveIdx = !m_activeProfileId.isEmpty()
      ? static_cast< int >( m_allProfileIds.indexOf( m_activeProfileId ) )
      : -1;
    if ( newActiveIdx >= 0 )
      m_activeProfileIndex = newActiveIdx;
    else if ( m_activeProfileIndex >= m_allProfileIds.size() )
      m_activeProfileIndex = m_allProfileIds.isEmpty() ? -1 : 0;
    emit allProfilesChanged();
    if ( m_activeProfileIndex != prevActiveIdx )
      emit activeProfileIndexChanged();
  }
}

void ProfileManager::updateActiveProfileIndex()
{
  int newIndex = m_allProfileIds.indexOf( m_activeProfileId );
  if ( m_activeProfileIndex != newIndex )
  {
    m_activeProfileIndex = newIndex;
    emit activeProfileIndexChanged();
  }
}

std::vector< int > ProfileManager::getHardwarePowerLimits()
{
  return m_hardwarePowerLimits;
}

bool ProfileManager::isCustomProfile( const QString &profileId ) const
{
  for ( const auto &p : m_customProfilesData )
  {
    if ( p.isObject() && p.toObject()["id"].toString() == profileId )
      return true;
  }
  return false;
}

// State map

QString ProfileManager::resolveStateMapToProfileId( const QString &state )
{
  if ( !m_stateMap.contains( state ) ) return QString();
  return m_stateMap[state].toString();
}

void ProfileManager::setBatchStateMapAsync( const std::map< QString, QString > &entries,
                                            QObject *context,
                                            std::function< void( bool, const QString & ) > callback )
{
  if ( !m_client || !m_client->isConnected() )
  {
    emit error( "Failed to update power state assignments via uccd" );
    if ( callback ) callback( false, QStringLiteral( "UCC daemon is unavailable" ) );
    return;
  }

  std::map< std::string, std::string > stdEntries;
  for ( const auto &[state, profileId] : entries )
    stdEntries[state.toStdString()] = profileId.toStdString();

  const quint64 stateSeq = ++m_stateMapSeq;
  ++m_inFlightStateMapMutations;
  QPointer< ProfileManager > self( this );
  QPointer< QObject > ctxGuard( context );
  const bool hasCtx = ( context != nullptr );
  m_client->setBatchStateMapAsync( stdEntries, this,
    [this, self, ctxGuard, hasCtx, stateSeq, entries, cb = std::move( callback )]( bool ok, const QString &err ) {
      if ( !self )
        return;
      if ( m_inFlightStateMapMutations > 0 )
        --m_inFlightStateMapMutations;
      auto reloadStateMapAndFinish = [this, self, ctxGuard, hasCtx, cb]( bool resultOk, const QString &resultErr ) {
        const quint64 reloadSeq = ++m_stateMapSeq;
        readUccdAsync( this, QStringLiteral( "GetSettingsJSON" ), {},
          [this, self, ctxGuard, hasCtx, reloadSeq, resultOk, resultErr, cb]( std::optional< QVariant > val ) {
            if ( !self )
              return;
            if ( reloadSeq == m_stateMapSeq && val )
            {
              QJsonParseError parseErr;
              const QJsonDocument doc = QJsonDocument::fromJson( val->toString().toUtf8(), &parseErr );
              if ( parseErr.error == QJsonParseError::NoError && doc.isObject() )
              {
                const QJsonObject settingsObj = doc.object();
                const QJsonValue sm = settingsObj.value( QStringLiteral( "stateMap" ) );
                if ( sm.isObject() )
                  m_stateMap = sm.toObject();
                m_keyboardLayout = settingsObj.value( QStringLiteral( "keyboardLayout" ) ).toString();
              }
            }
            if ( ( !hasCtx || ctxGuard ) && cb )
              cb( resultOk, resultErr );
          } );
      };
      if ( !ok )
      {
        emit error( err.isEmpty() ? QStringLiteral( "Failed to update power state assignments via uccd" ) : err );
        if ( stateSeq != m_stateMapSeq || m_inFlightStateMapMutations > 0 )
        {
          reloadStateMapAndFinish( false, err );
          return;
        }
        if ( ( !hasCtx || ctxGuard ) && cb )
          cb( false, err );
        return;
      }
      if ( stateSeq != m_stateMapSeq || m_inFlightStateMapMutations > 0 )
      {
        reloadStateMapAndFinish( true, QString() );
        return;
      }
      ++m_stateMapSeq;
      for ( const auto &[state, profileId] : entries )
      {
        if ( profileId.isEmpty() )
          m_stateMap.remove( state );
        else
          m_stateMap[state] = profileId;
      }
      if ( ( !hasCtx || ctxGuard ) && cb )
        cb( true, QString() );
    } );
}

// Custom profiles + stateMap (daemon-managed via D-Bus)

void ProfileManager::loadCustomProfilesFromSettings()
{
  if ( !m_client || !m_client->isConnected() ) return;

  if ( auto json = m_client->getCustomProfilesJSON() )
  {
    ++m_customProfilesGen;
    parseNamedJsonArray(
      QByteArray::fromRawData( json->data(), static_cast< qsizetype >( json->size() ) ),
      m_customProfilesData );
  }

  // stateMap and keyboardLayout live inside the settings object returned by GetSettingsJSON
  if ( auto settingsJson = m_client->getSettingsJSON() )
  {
    QJsonParseError parseErr;
    const QJsonDocument doc = QJsonDocument::fromJson(
      QByteArray::fromRawData( settingsJson->data(), static_cast< qsizetype >( settingsJson->size() ) ),
      &parseErr );
    if ( parseErr.error == QJsonParseError::NoError && doc.isObject() )
    {
      const QJsonObject settingsObj = doc.object();
      const QJsonValue sm = settingsObj.value( "stateMap" );
      if ( sm.isObject() )
      {
        ++m_stateMapSeq;
        m_stateMap = sm.toObject();
      }
      m_keyboardLayout = settingsObj.value( QStringLiteral( "keyboardLayout" ) ).toString();
    }
  }
}

// Built-in fan profiles (from daemon)

void ProfileManager::loadBuiltinFanProfiles()
{
  m_builtinFanProfileCache.clear();
  if ( !m_client || !m_client->isConnected() ) return;

  if ( auto json = m_client->getFanProfilesJSON() )
  {
    parseNamedJsonArray(
      QByteArray::fromRawData( json->data(), static_cast< qsizetype >( json->size() ) ),
      m_builtinFanProfilesData );
  }
}

// Custom fan profiles (daemon-managed via D-Bus)

void ProfileManager::loadCustomFanProfilesFromSettings()
{
  if ( !m_client || !m_client->isConnected() )
    return;

  auto jsonOpt = m_client->getCustomFanProfiles();
  if ( !jsonOpt ) return;

  ++m_customFanProfilesGen;
  parseNamedJsonArray(
    QByteArray::fromRawData( jsonOpt->data(), static_cast< qsizetype >( jsonOpt->size() ) ),
    m_customFanProfilesData );
}

std::optional< QString > ProfileManager::cachedFanProfile( const QString &fanProfileId ) const
{
  if ( fanProfileId.isEmpty() )
    return QStringLiteral( "{}" );

  // Check custom fan profiles first (by ID)
  if ( const QString customJson = extractSubProfileJson( m_customFanProfilesData, fanProfileId, false );
       !customJson.isEmpty() )
    return customJson;

  // Check built-in fan profile cache
  if ( const auto it = m_builtinFanProfileCache.constFind( fanProfileId );
       it != m_builtinFanProfileCache.constEnd() )
    return *it;

  return std::nullopt;
}

void ProfileManager::fetchBuiltinFanProfileAsync( const QString &fanProfileId,
                                                  QObject *context,
                                                  std::function< void( const QString & ) > callback )
{
  if ( const auto cached = cachedFanProfile( fanProfileId ) )
  {
    if ( callback )
      callback( *cached );
    return;
  }
  if ( !m_client || !m_client->isConnected() )
  {
    if ( callback )
      callback( QStringLiteral( "{}" ) );
    return;
  }
  QPointer< ProfileManager > self( this );
  QPointer< QObject > ctxGuard( context );
  const bool hasCtx = ( context != nullptr );
  const quint64 gen = m_refreshGen;
  readUccdAsync( this, QStringLiteral( "GetFanProfile" ), { fanProfileId },
    [this, self, ctxGuard, hasCtx, gen, fanProfileId, cb = std::move( callback )]( std::optional< QVariant > val ) {
      if ( !self )
        return;
      QString result = QStringLiteral( "{}" );
      if ( val )
      {
        const QString s = val->toString();
        if ( !s.isEmpty() && s != QLatin1String( "{}" ) )
        {
          if ( gen == m_refreshGen && m_connected )
            m_builtinFanProfileCache.insert( fanProfileId, s );
          result = s;
        }
      }
      if ( ( !hasCtx || ctxGuard ) && cb )
        cb( result );
    } );
}

void ProfileManager::prefetchBuiltinFanProfilesAsync( quint64 refreshGen, std::function< void() > done )
{
  QStringList pendingIds;
  for ( const auto &entry : m_builtinFanProfilesData )
  {
    if ( !entry.isObject() )
      continue;
    const QString id = entry.toObject().value( QStringLiteral( "id" ) ).toString();
    if ( id.isEmpty() || cachedFanProfile( id ).has_value() || pendingIds.contains( id ) )
      continue;
    pendingIds.append( id );
  }
  if ( pendingIds.isEmpty() || !m_connected || !m_client || !m_client->isConnected() )
  {
    if ( done )
      done();
    return;
  }

  struct PrefetchState : std::enable_shared_from_this< PrefetchState > {
    QStringList ids;
    int nextIndex = 0;
    int remaining = 0;
    std::function< void() > finish;

    void launchNext( QPointer< ProfileManager > self, quint64 refreshGen )
    {
      if ( !self || refreshGen != self->m_refreshGen )
        return;
      if ( nextIndex >= ids.size() )
        return;
      const QString id = ids.at( nextIndex++ );
      readUccdAsync( self.data(), QStringLiteral( "GetFanProfile" ), { id },
        [self, refreshGen, id, state = shared_from_this()]( std::optional< QVariant > val ) {
          if ( !self || refreshGen != self->m_refreshGen )
            return;
          if ( val )
          {
            const QString s = val->toString();
            if ( !s.isEmpty() && s != QLatin1String( "{}" ) )
              self->m_builtinFanProfileCache.insert( id, s );
          }
          if ( --state->remaining == 0 )
          {
            auto cb = std::move( state->finish );
            if ( cb )
              cb();
          }
          else
          {
            state->launchNext( self, refreshGen );
          }
        } );
    }
  };
  auto state = std::make_shared< PrefetchState >();
  state->ids = std::move( pendingIds );
  state->remaining = static_cast< int >( state->ids.size() );
  state->finish = std::move( done );
  QPointer< ProfileManager > self( this );
  constexpr int kMaxPrefetchInFlight = 4;
  const int initialBatch = std::min( kMaxPrefetchInFlight, static_cast< int >( state->ids.size() ) );
  for ( int i = 0; i < initialBatch; ++i )
    state->launchNext( self, refreshGen );
}

QString ProfileManager::getFanProfile( const QString &fanProfileId )
{
  if ( const auto cached = cachedFanProfile( fanProfileId ) )
    return *cached;

  // Fall back to daemon-provided built-in profiles
  if ( auto json = m_client->getFanProfile( fanProfileId.toStdString() ) )
  {
    const QString result = QString::fromStdString( *json );
    if ( !result.isEmpty() && result != QLatin1String( "{}" ) )
      m_builtinFanProfileCache.insert( fanProfileId, result );
    return result;
  }

  return "{}";
}

// Custom keyboard profiles (local storage, by ID)

void ProfileManager::loadCustomKeyboardProfilesFromSettings()
{
  if ( !m_client || !m_client->isConnected() )
    return;

  if ( auto jsonOpt = m_client->getCustomKeyboardProfiles() )
  {
    ++m_customKeyboardProfilesGen;
    parseNamedJsonArray(
      QByteArray::fromRawData( jsonOpt->data(), static_cast< qsizetype >( jsonOpt->size() ) ),
      m_customKeyboardProfilesData, &m_customKeyboardProfiles );
  }
}

QString ProfileManager::getKeyboardProfile( const QString &keyboardProfileId )
{
  bool found = false;
  const QString jsonStr = extractSubProfileJson( m_customKeyboardProfilesData, keyboardProfileId, true, &found );
  if ( !jsonStr.isEmpty() )
    return jsonStr;
  if ( found )
    qWarning() << "[ProfileManager] Keyboard profile" << keyboardProfileId << "has empty JSON";
  return "{}";
}

void ProfileManager::setKeyboardProfileAsync( const QString &keyboardProfileId,
                                              const QString &name,
                                              const QString &json,
                                              QObject *context,
                                              std::function< void( bool, const QString & ) > callback )
{
  if ( !m_client || !m_client->isConnected() )
  {
    if ( callback ) callback( false, QStringLiteral( "UCC daemon is unavailable" ) );
    return;
  }
  QPointer< ProfileManager > self( this );
  QPointer< QObject > ctxGuard( context );
  const bool hasCtx = ( context != nullptr );
  m_client->callBoolAsync(
    QStringLiteral( "SaveCustomKeyboardProfile" ),
    { keyboardProfileId, name, json },
    this,
    [this, self, ctxGuard, hasCtx, cb = std::move( callback )]( bool ok, const QString &err ) {
      if ( !self )
        return;
      if ( ok )
      {
        reloadCustomKeyboardProfilesAsync( [self, ctxGuard, hasCtx, cb, err]() {
          if ( !self )
            return;
          if ( ( !hasCtx || ctxGuard ) && cb )
            cb( true, err );
        } );
        return;
      }
      if ( ( !hasCtx || ctxGuard ) && cb )
        cb( ok, err );
    } );
}

void ProfileManager::deleteKeyboardProfileAsync( const QString &keyboardProfileId,
                                                 QObject *context,
                                                 std::function< void( bool, const QString & ) > callback )
{
  if ( !m_client || !m_client->isConnected() )
  {
    if ( callback ) callback( false, QStringLiteral( "UCC daemon is unavailable" ) );
    return;
  }
  QPointer< ProfileManager > self( this );
  QPointer< QObject > ctxGuard( context );
  const bool hasCtx = ( context != nullptr );
  m_client->callBoolAsync(
    QStringLiteral( "DeleteCustomKeyboardProfile" ),
    { keyboardProfileId },
    this,
    [this, self, ctxGuard, hasCtx, cb = std::move( callback )]( bool ok, const QString &err ) {
      if ( !self )
        return;
      if ( ok )
      {
        reloadCustomKeyboardProfilesAsync( [self, ctxGuard, hasCtx, cb, err]() {
          if ( !self )
            return;
          if ( ( !hasCtx || ctxGuard ) && cb )
            cb( true, err );
        } );
        return;
      }
      if ( ( !hasCtx || ctxGuard ) && cb )
        cb( ok, err );
    } );
}

void ProfileManager::reloadCustomProfilesAsync( std::function< void() > done )
{
  if ( !m_client || !m_client->isConnected() )
  {
    if ( done ) done();
    return;
  }
  const quint64 gen = ++m_customProfilesGen;
  const quint64 mutationSeq = m_profileMutationSeq;
  const quint64 stateSeq = m_stateMapSeq;
  ++m_inFlightCustomProfilesReloads;
  QPointer< ProfileManager > self( this );
  readUccdBatch( this,
    { QStringLiteral( "GetCustomProfilesJSON" ), QStringLiteral( "GetSettingsJSON" ) },
    [this, self, gen, mutationSeq, stateSeq, done = std::move( done )]( const QVariantMap &data ) {
      if ( !self )
        return;
      if ( m_inFlightCustomProfilesReloads > 0 )
        --m_inFlightCustomProfilesReloads;
      if ( gen == m_customProfilesGen && mutationSeq == m_profileMutationSeq )
      {
        if ( data.contains( QStringLiteral( "GetCustomProfilesJSON" ) ) )
        {
          parseNamedJsonArray(
            data.value( QStringLiteral( "GetCustomProfilesJSON" ) ).toString().toUtf8(),
            m_customProfilesData );
        }
        if ( stateSeq == m_stateMapSeq && data.contains( QStringLiteral( "GetSettingsJSON" ) ) )
        {
          QJsonParseError parseErr;
          const QJsonDocument doc = QJsonDocument::fromJson(
            data.value( QStringLiteral( "GetSettingsJSON" ) ).toString().toUtf8(), &parseErr );
          if ( parseErr.error == QJsonParseError::NoError && doc.isObject() )
          {
            const QJsonObject settingsObj = doc.object();
            const QJsonValue sm = settingsObj.value( QStringLiteral( "stateMap" ) );
            if ( sm.isObject() )
              m_stateMap = sm.toObject();
            m_keyboardLayout = settingsObj.value( QStringLiteral( "keyboardLayout" ) ).toString();
          }
        }
        updateAllProfiles();
        updateActiveProfileIndex();
      }
      if ( done ) done();
    } );
}

void ProfileManager::reloadCustomFanProfilesAsync( std::function< void() > done )
{
  if ( !m_client || !m_client->isConnected() )
  {
    if ( done ) done();
    return;
  }
  const quint64 gen = ++m_customFanProfilesGen;
  QPointer< ProfileManager > self( this );
  readUccdAsync( this, QStringLiteral( "GetCustomFanProfilesJSON" ), {},
    [this, self, gen, done = std::move( done )]( std::optional< QVariant > val ) {
      if ( !self )
        return;
      if ( gen == m_customFanProfilesGen && val )
      {
        parseNamedJsonArray( val->toString().toUtf8(), m_customFanProfilesData );
      }
      if ( done ) done();
    } );
}

void ProfileManager::reloadCustomKeyboardProfilesAsync( std::function< void() > done )
{
  if ( !m_client || !m_client->isConnected() )
  {
    if ( done ) done();
    return;
  }
  const quint64 gen = ++m_customKeyboardProfilesGen;
  QPointer< ProfileManager > self( this );
  readUccdAsync( this, QStringLiteral( "GetCustomKeyboardProfilesJSON" ), {},
    [this, self, gen, done = std::move( done )]( std::optional< QVariant > val ) {
      if ( !self )
        return;
      if ( gen == m_customKeyboardProfilesGen && val )
      {
        parseNamedJsonArray( val->toString().toUtf8(), m_customKeyboardProfilesData, &m_customKeyboardProfiles );
        emit customKeyboardProfilesChanged();
      }
      if ( done ) done();
    } );
}

void ProfileManager::deleteProfileAsync(
  const QString &profileId,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  if ( !m_connected || !m_client )
  {
    emit error( "Failed to delete profile via uccd: " + profileId );
    if ( callback ) callback( false, QStringLiteral( "UCC daemon is unavailable" ) );
    return;
  }
  ++m_profileMutationSeq;
  ++m_stateMapSeq;
  ++m_inFlightProfileMutations;
  QPointer< ProfileManager > self( this );
  QPointer< QObject > ctxGuard( context );
  const bool hasCtx = ( context != nullptr );
  m_client->callBoolAsync(
    QStringLiteral( "DeleteCustomProfile" ),
    { profileId },
    this,
    [this, self, ctxGuard, hasCtx, profileId, cb = std::move( callback )]( bool ok, const QString &err ) {
      if ( !self )
        return;
      if ( m_inFlightProfileMutations > 0 )
        --m_inFlightProfileMutations;
      if ( !ok )
      {
        emit error( "Failed to delete profile via uccd: " + profileId );
        if ( ( !hasCtx || ctxGuard ) && cb )
          cb( false, err );
        return;
      }
      qDebug() << "Profile deleted:" << profileId;
      reloadCustomProfilesAsync( [self, ctxGuard, hasCtx, cb]() {
        if ( !self )
          return;
        if ( ( !hasCtx || ctxGuard ) && cb )
          cb( true, QString() );
      } );
    } );
}

void ProfileManager::renameKeyboardProfileAsync(
  const QString &keyboardProfileId,
  const QString &newName,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  if ( newName.isEmpty() || !m_client || !m_client->isConnected() )
  {
    if ( callback ) callback( false, QStringLiteral( "Invalid keyboard profile rename request" ) );
    return;
  }
  QString existingJson = getKeyboardProfile( keyboardProfileId );
  if ( existingJson.isEmpty() || existingJson == "{}" )
  {
    if ( callback ) callback( false, QStringLiteral( "Keyboard profile not found" ) );
    return;
  }
  setKeyboardProfileAsync( keyboardProfileId, newName, existingJson, context, std::move( callback ) );
}

void ProfileManager::setFanProfileAsync(
  const QString &fanProfileId,
  const QString &name,
  const QString &json,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  if ( !m_client || !m_client->isConnected() )
  {
    if ( callback ) callback( false, QStringLiteral( "UCC daemon is unavailable" ) );
    return;
  }
  QPointer< ProfileManager > self( this );
  QPointer< QObject > ctxGuard( context );
  const bool hasCtx = ( context != nullptr );
  m_client->callBoolAsync(
    QStringLiteral( "SaveCustomFanProfile" ),
    { fanProfileId, name, json },
    this,
    [this, self, ctxGuard, hasCtx, cb = std::move( callback )]( bool ok, const QString &err ) {
      if ( !self )
        return;
      if ( ok )
      {
        reloadCustomFanProfilesAsync( [self, ctxGuard, hasCtx, cb, err]() {
          if ( !self )
            return;
          if ( ( !hasCtx || ctxGuard ) && cb )
            cb( true, err );
        } );
        return;
      }
      if ( ( !hasCtx || ctxGuard ) && cb )
        cb( false, err );
    } );
}

void ProfileManager::deleteFanProfileAsync(
  const QString &fanProfileId,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  if ( !m_client || !m_client->isConnected() )
  {
    if ( callback ) callback( false, QStringLiteral( "UCC daemon is unavailable" ) );
    return;
  }
  QPointer< ProfileManager > self( this );
  QPointer< QObject > ctxGuard( context );
  const bool hasCtx = ( context != nullptr );
  m_client->callBoolAsync(
    QStringLiteral( "DeleteCustomFanProfile" ),
    { fanProfileId },
    this,
    [this, self, ctxGuard, hasCtx, cb = std::move( callback )]( bool ok, const QString &err ) {
      if ( !self )
        return;
      if ( ok )
      {
        reloadCustomFanProfilesAsync( [self, ctxGuard, hasCtx, cb, err]() {
          if ( !self )
            return;
          if ( ( !hasCtx || ctxGuard ) && cb )
            cb( true, err );
        } );
        return;
      }
      if ( ( !hasCtx || ctxGuard ) && cb )
        cb( false, err );
    } );
}

void ProfileManager::renameFanProfileAsync(
  const QString &fanProfileId,
  const QString &newName,
  QObject *context,
  std::function< void( bool, const QString & ) > callback )
{
  if ( newName.isEmpty() || !m_client || !m_client->isConnected() )
  {
    if ( callback ) callback( false, QStringLiteral( "Invalid fan profile rename request" ) );
    return;
  }
  const QString existingJson = extractSubProfileJson( m_customFanProfilesData, fanProfileId, false );
  if ( existingJson.isEmpty() )
  {
    if ( callback ) callback( false, QStringLiteral( "Fan profile not found" ) );
    return;
  }
  setFanProfileAsync( fanProfileId, newName, existingJson, context, std::move( callback ) );
}

} // namespace ucc
