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
#include <QUuid>
#include <QFile>

namespace ucc
{

// Construction

ProfileManager::ProfileManager( UccdClient *client, QObject *parent )
  : QObject( parent )
  , m_ownedClient( client ? nullptr : std::make_unique< UccdClient >( nullptr ) )
  , m_client( client ? client : m_ownedClient.get() )
{
  m_connected = m_client->isConnected();

  // Load custom fan profiles via D-Bus (best-effort if disconnected)
  loadCustomFanProfilesFromSettings();

  // Load custom keyboard profiles via D-Bus
  loadCustomKeyboardProfilesFromSettings();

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
    m_connected = connected;
    if ( connected )
    {
      qInfo() << "[ProfileManager] uccd connected/restarted — reloading data";
      m_hardwarePowerLimits = m_client->getODMPowerLimits().value_or( std::vector< int >() );
      loadBuiltinFanProfiles();
      loadCustomFanProfilesFromSettings();
      loadCustomProfilesFromSettings();
      loadCustomKeyboardProfilesFromSettings();
      updateProfiles( true );
    }
    emit connectedChanged();
  } );

  if ( m_connected )
  {
    // Fetch hardware power limits immediately
    m_hardwarePowerLimits = m_client->getODMPowerLimits().value_or( std::vector< int >() );

    // Fetch built-in fan profiles from daemon (id + name)
    loadBuiltinFanProfiles();

    // Load custom profiles from daemon
    loadCustomProfilesFromSettings();
    loadCustomKeyboardProfilesFromSettings();
  }
  emit connectedChanged();
}

// Refresh / update

void ProfileManager::refresh()
{
  if ( m_connected )
  {
    loadBuiltinFanProfiles();
    loadCustomFanProfilesFromSettings();
    loadCustomProfilesFromSettings();
    loadCustomKeyboardProfilesFromSettings();
  }
  updateProfiles( true );
}

void ProfileManager::updateProfiles( bool forceRefresh )
{
  // Fetch default profiles if not already loaded
  if ( m_defaultProfilesData.isEmpty() )
  {
    try {
      if ( auto json = m_client->getDefaultProfilesJSON() )
      {
        QJsonParseError parseErr;
        const QJsonDocument doc = QJsonDocument::fromJson( QString::fromStdString( *json ).toUtf8(), &parseErr );
        if ( parseErr.error == QJsonParseError::NoError && doc.isArray() )
        {
          QJsonArray newData = doc.array();
          QStringList newNames;
          for ( const auto &profile : newData )
          {
            if ( profile.isObject() )
            {
              const QString name = profile.toObject()["name"].toString();
              if ( !name.isEmpty() )
                newNames.append( name );
            }
          }
          m_defaultProfilesData = std::move( newData );
          m_defaultProfiles = std::move( newNames );
        }
      }
    } catch ( const std::exception &e ) {
      qWarning() << "Failed to get default profiles:" << e.what();
    }
  }

  emit defaultProfilesChanged();
  emit customProfilesChanged();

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
          emit powerStateChanged();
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
  bool activeProfileResolved = !forceRefresh && !m_activeProfileId.isEmpty();
  if ( !activeProfileResolved && !m_powerState.isEmpty() )
  {
    if ( QString mapped = resolveStateMapToProfileId( m_powerState ); !mapped.isEmpty() )
    {
      activeProfileResolved = true;
      if ( m_activeProfileId != mapped )
      {
        m_activeProfileId = mapped;
        emit activeProfileChanged();
      }
    }
  }

  // Fallback: ask daemon for currently running profile (e.g. fresh install, no stateMap yet)
  if ( !activeProfileResolved )
  {
    try
    {
      if ( auto json = m_client->getActiveProfileJSON() )
      {
        QJsonDocument doc = QJsonDocument::fromJson( QString::fromStdString( *json ).toUtf8() );
        if ( doc.isObject() )
        {
          QJsonObject obj = doc.object();
          QString id = obj["id"].toString();

          if ( !id.isEmpty() && m_activeProfileId != id )
          {
            m_activeProfileId = id;
            emit activeProfileChanged();
          }
        }
      }
    } catch ( const std::exception &e ) {
      qWarning() << "Failed to get active profile:" << e.what();
    }
  }

  // Query the daemon's live active profile to learn the current keyboard and
  // fan sub-profile IDs. These may differ from the stored profile if a remote
  // client (e.g. the tray applet) changed them at runtime.
  try
  {
    if ( auto json = m_client->getActiveProfileJSON() )
    {
      QJsonParseError parseErr;
      const QJsonDocument doc = QJsonDocument::fromJson( QString::fromStdString( *json ).toUtf8(), &parseErr );
      if ( parseErr.error == QJsonParseError::NoError && doc.isObject() )
      {
        const QJsonObject obj = doc.object();

        // Keyboard profile ID (update even when cleared to "")
        const QString kbId = obj[ "selectedKeyboardProfile" ].toString();
        if ( kbId != m_activeKeyboardProfileId )
        {
          m_activeKeyboardProfileId = kbId;
          emit activeKeyboardProfileChanged( kbId );
        }

        // Fan profile ID (update even when cleared to "")
        const auto fanObj = obj[ "fan" ].toObject();
        const QString fpId = fanObj[ "fanProfile" ].toString();
        if ( fpId != m_activeFanProfileId )
        {
          m_activeFanProfileId = fpId;
          emit activeFanProfileChanged( fpId );
        }
      }
    }
  }
  catch ( ... ) {}

  updateAllProfiles();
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
    if ( p.isObject() && p.toObject()["id"].toString() == profileId )
      return p.toObject()["name"].toString();
  }
  for ( const auto &p : m_defaultProfilesData )
  {
    if ( p.isObject() && p.toObject()["id"].toString() == profileId )
      return p.toObject()["name"].toString();
  }
  return QString();
}

QString ProfileManager::profileIdByName( const QString &profileName ) const
{
  if ( profileName.isEmpty() ) return QString();

  // Search custom profiles first
  for ( const auto &p : m_customProfilesData )
  {
    if ( p.isObject() && p.toObject()["name"].toString() == profileName )
      return p.toObject()["id"].toString();
  }
  for ( const auto &p : m_defaultProfilesData )
  {
    if ( p.isObject() && p.toObject()["name"].toString() == profileName )
      return p.toObject()["id"].toString();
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
  emit customProfilesChanged();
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
      m_customProfiles.clear();
      for ( const auto &v : m_customProfilesData )
      {
        if ( v.isObject() )
        {
          const QString n = v.toObject().value( "name" ).toString();
          if ( !n.isEmpty() )
            m_customProfiles.append( n );
        }
      }
      ++m_customProfilesGen;
      emit customProfilesChanged();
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
  emit customProfilesChanged();
  updateAllProfiles();
  updateActiveProfileIndex();
  qDebug() << "Profile deleted:" << profileId;
}

QString ProfileManager::createProfileFromDefault( const QString &name )
{
  if ( !m_connected )
  {
    emit error( "Not connected to uccd" );
    return QString();
  }

  auto defaultJson = m_client->getDefaultValuesProfileJSON();
  if ( !defaultJson )
  {
    emit error( "Failed to get default profile template" );
    return QString();
  }

  QJsonDocument doc = QJsonDocument::fromJson( QString::fromStdString( *defaultJson ).toUtf8() );
  if ( !doc.isObject() )
  {
    emit error( "Invalid default profile template" );
    return QString();
  }

  QJsonObject profileObj = doc.object();
  QString id = QUuid::createUuid().toString( QUuid::WithoutBraces );
  profileObj["name"] = name;
  profileObj["id"] = id;
  QString profileJSON = QJsonDocument( profileObj ).toJson( QJsonDocument::Compact );

  if ( !m_client->saveCustomProfile( profileJSON.toStdString() ) )
  {
    emit error( "Failed to save new profile via uccd" );
    return QString();
  }

  ++m_profileMutationSeq;
  loadCustomProfilesFromSettings();
  emit customProfilesChanged();
  updateAllProfiles();
  updateActiveProfileIndex();
  qDebug() << "Created new profile from default:" << name;
  return profileJSON;
}

// Profile details

QString ProfileManager::getProfileDetails( const QString &profileId )
{
  // Search in custom profiles first
  for ( const auto &profile : m_customProfilesData )
  {
    if ( profile.toObject()["id"].toString() == profileId )
      return QJsonDocument( profile.toObject() ).toJson( QJsonDocument::Compact );
  }
  // Then default profiles
  for ( const auto &profile : m_defaultProfilesData )
  {
    if ( profile.toObject()["id"].toString() == profileId )
      return QJsonDocument( profile.toObject() ).toJson( QJsonDocument::Compact );
  }
  return QString();
}

// Profile changed signal (from daemon)

void ProfileManager::onProfileChanged( const std::string &profileId,
                                       const std::string &keyboardProfileId,
                                       const std::string &fanProfileId )
{
  ++m_activeProfileRequestSeq;
  const QString qId = QString::fromStdString( profileId );

  if ( !qId.isEmpty() && m_activeProfileId != qId )
  {
    m_activeProfileId = qId;
    emit activeProfileChanged();
    qDebug() << "Active profile updated from signal:" << qId;
  }

  // Propagate keyboard / fan sub-profile changes regardless of whether the
  // top-level profile ID changed. Clients that only care about sub-profiles
  // (e.g. keyboard editor combo) listen to these dedicated signals.
  if ( const QString kbId = QString::fromStdString( keyboardProfileId );
       kbId != m_activeKeyboardProfileId )
  {
    m_activeKeyboardProfileId = kbId;
    emit activeKeyboardProfileChanged( kbId );
    qDebug() << "Active keyboard profile updated from signal:" << kbId;
  }

  if ( const QString fpId = QString::fromStdString( fanProfileId );
       fpId != m_activeFanProfileId )
  {
    m_activeFanProfileId = fpId;
    emit activeFanProfileChanged( fpId );
    qDebug() << "Active fan profile updated from signal:" << fpId;
  }

  updateProfiles();
}

void ProfileManager::onPowerStateChanged( const QString &state )
{
  ++m_activeProfileRequestSeq;
  qDebug() << "Power state changed:" << state;

  m_powerState = state;
  emit powerStateChanged();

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
    m_activeProfileId = desiredProfileId;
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

  // Default profiles
  for ( const auto &p : m_defaultProfilesData )
  {
    if ( p.isObject() )
    {
      newAllProfiles.append( p.toObject()["name"].toString() );
      newAllProfileIds.append( p.toObject()["id"].toString() );
    }
  }
  // Custom profiles
  for ( const auto &p : m_customProfilesData )
  {
    if ( p.isObject() )
    {
      newAllProfiles.append( p.toObject()["name"].toString() );
      newAllProfileIds.append( p.toObject()["id"].toString() );
    }
  }

  if ( m_allProfiles != newAllProfiles || m_allProfileIds != newAllProfileIds )
  {
    m_allProfiles = newAllProfiles;
    m_allProfileIds = newAllProfileIds;
    emit allProfilesChanged();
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

void ProfileManager::setActiveProfileByIndex( int index )
{
  if ( index >= 0 && index < m_allProfileIds.size() )
  {
    setActiveProfile( m_allProfileIds.at( index ) );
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

bool ProfileManager::setStateMap( const QString &state, const QString &profileId )
{
  if ( !m_client || !m_client->isConnected() ) return false;
  if ( !m_client->setStateMap( state.toStdString(), profileId.toStdString() ) )
    return false;
  ++m_stateMapSeq;
  if ( profileId.isEmpty() )
    m_stateMap.remove( state );
  else
    m_stateMap[state] = profileId;
  return true;
}

bool ProfileManager::setBatchStateMap( const std::map< QString, QString > &entries )
{
  if ( !m_client || !m_client->isConnected() ) return false;

  std::map< std::string, std::string > stdEntries;
  for ( const auto &[state, profileId] : entries )
    stdEntries[state.toStdString()] = profileId.toStdString();

  if ( !m_client->setBatchStateMap( stdEntries ) )
  {
    emit error( "Failed to update power state assignments via uccd" );
    return false;
  }

  ++m_stateMapSeq;
  for ( const auto &[state, profileId] : entries )
  {
    if ( profileId.isEmpty() )
      m_stateMap.remove( state );
    else
      m_stateMap[state] = profileId;
  }
  return true;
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
  QPointer< ProfileManager > self( this );
  QPointer< QObject > ctxGuard( context );
  const bool hasCtx = ( context != nullptr );
  m_client->setBatchStateMapAsync( stdEntries, this,
    [this, self, ctxGuard, hasCtx, stateSeq, entries, cb = std::move( callback )]( bool ok, const QString &err ) {
      if ( !self )
        return;
      auto reloadStateMapAndFinish = [this, self, ctxGuard, hasCtx, cb]( bool resultOk, const QString &resultErr ) {
        const quint64 reloadSeq = m_stateMapSeq;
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
                const QJsonValue sm = doc.object().value( QStringLiteral( "stateMap" ) );
                if ( sm.isObject() )
                  m_stateMap = sm.toObject();
              }
            }
            if ( ( !hasCtx || ctxGuard ) && cb )
              cb( resultOk, resultErr );
          } );
      };
      if ( !ok )
      {
        emit error( err.isEmpty() ? QStringLiteral( "Failed to update power state assignments via uccd" ) : err );
        if ( stateSeq != m_stateMapSeq )
        {
          reloadStateMapAndFinish( false, err );
          return;
        }
        if ( ( !hasCtx || ctxGuard ) && cb )
          cb( false, err );
        return;
      }
      if ( stateSeq != m_stateMapSeq )
      {
        reloadStateMapAndFinish( true, QString() );
        return;
      }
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
    QJsonParseError parseErr;
    const QJsonDocument doc = QJsonDocument::fromJson( QByteArray::fromStdString( *json ), &parseErr );
    if ( parseErr.error == QJsonParseError::NoError && doc.isArray() )
    {
      QJsonArray newData = doc.array();
      QStringList newNames;
      for ( const auto &value : newData )
      {
        if ( !value.isObject() ) continue;
        const QString name = value.toObject().value( "name" ).toString();
        if ( !name.isEmpty() )
          newNames.append( name );
      }
      m_customProfilesData = std::move( newData );
      m_customProfiles = std::move( newNames );
    }
  }

  // stateMap lives inside the settings object returned by GetSettingsJSON
  if ( auto settingsJson = m_client->getSettingsJSON() )
  {
    QJsonParseError parseErr;
    const QJsonDocument doc = QJsonDocument::fromJson( QByteArray::fromStdString( *settingsJson ), &parseErr );
    if ( parseErr.error == QJsonParseError::NoError && doc.isObject() )
    {
      const QJsonValue sm = doc.object().value( "stateMap" );
      if ( sm.isObject() )
      {
        ++m_stateMapSeq;
        m_stateMap = sm.toObject();
      }
    }
  }
}

void ProfileManager::saveCustomProfilesToSettings()
{
  // No-op: profiles and stateMap are managed by uccd via D-Bus.
}

// Built-in fan profiles (from daemon)

void ProfileManager::loadBuiltinFanProfiles()
{
  if ( !m_client || !m_client->isConnected() ) return;

  if ( auto json = m_client->getFanProfilesJSON() )
  {
    QJsonParseError parseErr;
    const QJsonDocument doc = QJsonDocument::fromJson( QString::fromStdString( *json ).toUtf8(), &parseErr );
    if ( parseErr.error == QJsonParseError::NoError && doc.isArray() )
    {
      QJsonArray newData = doc.array();
      QStringList newNames;
      for ( const auto &val : newData )
      {
        if ( val.isObject() )
        {
          const QString name = val.toObject().value( "name" ).toString();
          if ( !name.isEmpty() )
            newNames.append( name );
        }
      }
      m_builtinFanProfilesData = std::move( newData );
      m_builtinFanProfiles = std::move( newNames );
    }
  }
}

// Custom fan profiles (daemon-managed via D-Bus)

void ProfileManager::loadCustomFanProfilesFromSettings()
{
  if ( !m_client || !m_client->isConnected() )
    return;

  auto jsonOpt = m_client->getCustomFanProfiles();
  if ( !jsonOpt ) return;

  QJsonParseError parseErr;
  const QJsonDocument doc = QJsonDocument::fromJson( QByteArray::fromStdString( *jsonOpt ), &parseErr );
  if ( parseErr.error != QJsonParseError::NoError || !doc.isArray() ) return;

  QJsonArray newData = doc.array();
  QStringList newNames;
  for ( const auto &val : newData )
  {
    if ( !val.isObject() ) continue;
    const QString name = val.toObject().value( "name" ).toString();
    if ( !name.isEmpty() )
      newNames.append( name );
  }
  m_customFanProfilesData = std::move( newData );
  m_customFanProfiles = std::move( newNames );
}

void ProfileManager::saveCustomFanProfilesToSettings()
{
  // No-op: fan profiles are managed by uccd via D-Bus.
}

QString ProfileManager::getFanProfile( const QString &fanProfileId )
{
  // Check custom fan profiles first (by ID)
  for ( const auto &v : m_customFanProfilesData )
  {
    if ( !v.isObject() ) continue;

    QJsonObject o = v.toObject();
    if ( o.value( "id" ).toString() != fanProfileId ) continue;

    QJsonValue jv = o.value( "json" );
    if ( jv.isObject() )
      return QJsonDocument( jv.toObject() ).toJson( QJsonDocument::Compact );
    if ( jv.isString() )
    {
      QString s = jv.toString();
      if ( !s.trimmed().isEmpty() ) return s;
    }
  }

  // Fall back to daemon-provided built-in profiles
  if ( auto json = m_client->getFanProfile( fanProfileId.toStdString() ) )
    return QString::fromStdString( *json );

  return "{}";
}

bool ProfileManager::setFanProfile( const QString &fanProfileId, const QString &name, const QString &json )
{
  if ( !m_client || !m_client->isConnected() ) return false;

  if ( !m_client->saveCustomFanProfile( fanProfileId.toStdString(), name.toStdString(), json.toStdString() ) )
    return false;

  loadCustomFanProfilesFromSettings();
  emit customFanProfilesChanged();
  return true;
}

bool ProfileManager::deleteFanProfile( const QString &fanProfileId )
{
  if ( !m_client || !m_client->isConnected() ) return false;

  if ( !m_client->deleteCustomFanProfile( fanProfileId.toStdString() ) )
    return false;

  loadCustomFanProfilesFromSettings();
  emit customFanProfilesChanged();
  return true;
}

bool ProfileManager::renameFanProfile( const QString &fanProfileId, const QString &newName )
{
  if ( newName.isEmpty() || !m_client || !m_client->isConnected() ) return false;

  // Fetch existing JSON, then re-save with new name.
  QString existingJson;
  for ( const auto &v : m_customFanProfilesData )
  {
    if ( !v.isObject() ) continue;
    QJsonObject o = v.toObject();
    if ( o.value( "id" ).toString() != fanProfileId ) continue;

    QJsonValue jv = o.value( "json" );
    if ( jv.isObject() )
      existingJson = QJsonDocument( jv.toObject() ).toJson( QJsonDocument::Compact );
    else if ( jv.isString() )
      existingJson = jv.toString();
    break;
  }
  if ( existingJson.isEmpty() ) return false;

  if ( !m_client->saveCustomFanProfile( fanProfileId.toStdString(), newName.toStdString(), existingJson.toStdString() ) )
    return false;

  loadCustomFanProfilesFromSettings();
  emit customFanProfilesChanged();
  return true;
}

// Custom keyboard profiles (local storage, by ID)

void ProfileManager::loadCustomKeyboardProfilesFromSettings()
{
  if ( !m_client || !m_client->isConnected() )
    return;

  if ( auto jsonOpt = m_client->getCustomKeyboardProfiles() )
  {
    QJsonParseError parseErr;
    const QJsonDocument doc = QJsonDocument::fromJson( QByteArray::fromStdString( *jsonOpt ), &parseErr );
    if ( parseErr.error == QJsonParseError::NoError && doc.isArray() )
    {
      QJsonArray newData = doc.array();
      QStringList newNames;
      for ( const auto &val : newData )
      {
        if ( val.isObject() )
        {
          const QString name = val.toObject().value( "name" ).toString();
          if ( !name.isEmpty() )
            newNames.append( name );
        }
      }
      m_customKeyboardProfilesData = std::move( newData );
      m_customKeyboardProfiles = std::move( newNames );
    }
  }
}

void ProfileManager::saveCustomKeyboardProfilesToSettings()
{
  // Now managed directly via D-Bus per-profile additions/deletions.
}

QString ProfileManager::getKeyboardProfile( const QString &keyboardProfileId )
{
  for ( const auto &v : m_customKeyboardProfilesData )
  {
    if ( v.isObject() )
    {
      QJsonObject o = v.toObject();
      if ( o.value( "id" ).toString() == keyboardProfileId )
      {
        QJsonValue jsonVal = o.value( "json" );
        if ( jsonVal.isString() )
        {
          QString jsonStr = jsonVal.toString().trimmed();
          if ( !jsonStr.isEmpty() )
            return jsonStr;
        }
        else if ( jsonVal.isObject() )
        {
          // json field is a nested object - serialize back to compact string
          return QString::fromUtf8( QJsonDocument( jsonVal.toObject() ).toJson( QJsonDocument::Compact ) );
        }

        qWarning() << "[ProfileManager] Keyboard profile" << keyboardProfileId << "has empty JSON";
      }
    }
  }
  return "{}";
}

bool ProfileManager::setKeyboardProfile( const QString &keyboardProfileId, const QString &name, const QString &json )
{
  if ( !m_client || !m_client->isConnected() ) return false;

  bool success = m_client->saveCustomKeyboardProfile( keyboardProfileId.toStdString(), name.toStdString(), json.toStdString() );
  if ( success )
  {
    loadCustomKeyboardProfilesFromSettings();
    emit customKeyboardProfilesChanged();
  }
  return success;
}

bool ProfileManager::deleteKeyboardProfile( const QString &keyboardProfileId )
{
  if ( !m_client || !m_client->isConnected() ) return false;

  bool success = m_client->deleteCustomKeyboardProfile( keyboardProfileId.toStdString() );
  if ( success )
  {
    loadCustomKeyboardProfilesFromSettings();
    emit customKeyboardProfilesChanged();
  }
  return success;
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

bool ProfileManager::renameKeyboardProfile( const QString &keyboardProfileId, const QString &newName )
{
  if ( newName.isEmpty() || !m_client || !m_client->isConnected() ) return false;

  // Retrieve current json directly from our array before saving
  QString existingJson = getKeyboardProfile( keyboardProfileId );
  if ( existingJson.isEmpty() || existingJson == "{}" ) return false;
  
  bool success = m_client->saveCustomKeyboardProfile( keyboardProfileId.toStdString(), newName.toStdString(), existingJson.toStdString() );
  if ( success )
  {
    loadCustomKeyboardProfilesFromSettings();
    emit customKeyboardProfilesChanged();
  }
  return success;
}

// Settings JSON

QString ProfileManager::getSettingsJSON()
{
  try {
    if ( auto json = m_client->getSettingsJSON() )
      return QString::fromStdString( *json );
  } catch ( const std::exception &e ) {
    qWarning() << "Failed to get settings JSON:" << e.what();
  }
  return "{}";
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
          QJsonParseError parseErr;
          const QJsonDocument doc = QJsonDocument::fromJson(
            data.value( QStringLiteral( "GetCustomProfilesJSON" ) ).toString().toUtf8(), &parseErr );
          if ( parseErr.error == QJsonParseError::NoError && doc.isArray() )
          {
            QJsonArray newData = doc.array();
            QStringList newNames;
            for ( const auto &v : newData )
            {
              if ( v.isObject() )
              {
                const QString n = v.toObject()["name"].toString();
                if ( !n.isEmpty() )
                  newNames.append( n );
              }
            }
            m_customProfilesData = std::move( newData );
            m_customProfiles = std::move( newNames );
            emit customProfilesChanged();
          }
        }
        if ( stateSeq == m_stateMapSeq && data.contains( QStringLiteral( "GetSettingsJSON" ) ) )
        {
          QJsonParseError parseErr;
          const QJsonDocument doc = QJsonDocument::fromJson(
            data.value( QStringLiteral( "GetSettingsJSON" ) ).toString().toUtf8(), &parseErr );
          if ( parseErr.error == QJsonParseError::NoError && doc.isObject() )
          {
            const QJsonValue sm = doc.object().value( QStringLiteral( "stateMap" ) );
            if ( sm.isObject() )
              m_stateMap = sm.toObject();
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
        QJsonParseError parseErr;
        const QJsonDocument doc = QJsonDocument::fromJson( val->toString().toUtf8(), &parseErr );
        if ( parseErr.error == QJsonParseError::NoError && doc.isArray() )
        {
          QJsonArray newData = doc.array();
          QStringList newNames;
          for ( const auto &v : newData )
          {
            if ( v.isObject() )
            {
              const QString name = v.toObject().value( "name" ).toString();
              if ( !name.isEmpty() )
                newNames.append( name );
            }
          }
          m_customFanProfilesData = std::move( newData );
          m_customFanProfiles = std::move( newNames );
        }
      }
      emit customFanProfilesChanged();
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
        QJsonParseError parseErr;
        const QJsonDocument doc = QJsonDocument::fromJson( val->toString().toUtf8(), &parseErr );
        if ( parseErr.error == QJsonParseError::NoError && doc.isArray() )
        {
          QJsonArray newData = doc.array();
          QStringList newNames;
          for ( const auto &v : newData )
          {
            if ( v.isObject() )
            {
              const QString name = v.toObject().value( "name" ).toString();
              if ( !name.isEmpty() )
                newNames.append( name );
            }
          }
          m_customKeyboardProfilesData = std::move( newData );
          m_customKeyboardProfiles = std::move( newNames );
        }
      }
      emit customKeyboardProfilesChanged();
      if ( done ) done();
    } );
}

void ProfileManager::createProfileFromDefaultAsync(
  const QString &name,
  QObject *context,
  std::function< void( const QString &, const QString & ) > callback )
{
  if ( !m_connected || !m_client )
  {
    emit error( "Not connected to uccd" );
    if ( callback ) callback( QString(), QStringLiteral( "Not connected to uccd" ) );
    return;
  }
  QPointer< ProfileManager > self( this );
  QPointer< QObject > ctxGuard( context );
  const bool hasCtx = ( context != nullptr );
  readUccdAsync( this, QStringLiteral( "GetDefaultValuesProfileJSON" ), {},
    [this, self, ctxGuard, hasCtx, name, cb = std::move( callback )]( std::optional< QVariant > val ) mutable {
      if ( !self || ( hasCtx && !ctxGuard ) )
        return;
      if ( !val )
      {
        emit error( "Failed to get default profile template" );
        if ( ( !hasCtx || ctxGuard ) && cb )
          cb( QString(), QStringLiteral( "Failed to get default profile template" ) );
        return;
      }
      QJsonDocument doc = QJsonDocument::fromJson( val->toString().toUtf8() );
      if ( !doc.isObject() )
      {
        emit error( "Invalid default profile template" );
        if ( ( !hasCtx || ctxGuard ) && cb )
          cb( QString(), QStringLiteral( "Invalid default profile template" ) );
        return;
      }
      QJsonObject profileObj = doc.object();
      const QString id = QUuid::createUuid().toString( QUuid::WithoutBraces );
      profileObj["name"] = name;
      profileObj["id"] = id;
      const QString profileJSON = QJsonDocument( profileObj ).toJson( QJsonDocument::Compact );
      saveProfileAsync( profileJSON, ctxGuard.data(),
        [ctxGuard, hasCtx, profileJSON, cb = std::move( cb )]( bool ok, const QString &err ) {
          if ( ( !hasCtx || ctxGuard ) && cb )
            cb( ok ? profileJSON : QString(), err );
        } );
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
  QString existingJson;
  for ( const auto &v : m_customFanProfilesData )
  {
    if ( !v.isObject() ) continue;
    QJsonObject o = v.toObject();
    if ( o.value( "id" ).toString() != fanProfileId ) continue;
    QJsonValue jv = o.value( "json" );
    if ( jv.isObject() )
      existingJson = QJsonDocument( jv.toObject() ).toJson( QJsonDocument::Compact );
    else if ( jv.isString() )
      existingJson = jv.toString();
    break;
  }
  if ( existingJson.isEmpty() )
  {
    if ( callback ) callback( false, QStringLiteral( "Fan profile not found" ) );
    return;
  }
  setFanProfileAsync( fanProfileId, newName, existingJson, context, std::move( callback ) );
}

} // namespace ucc
