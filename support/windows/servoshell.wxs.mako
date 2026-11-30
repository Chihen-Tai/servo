<Wix xmlns="http://wixtoolset.org/schemas/v4/wxs">
  <Package Name="Ferrate"
           Manufacturer="Ferrate"
           UpgradeCode="5d6f1f39-8a0e-4c6b-9a57-2f3e1c0b7a41"
           Language="1033"
           Codepage="1252"
           Version="0.8.0"
           InstallerVersion="200">
    <SummaryInformation Keywords="Installer"
                        Description="Ferrate Installer"
                        Manufacturer="Ferrate"/>
    <MajorUpgrade AllowDowngrades="yes"/>
    <Media Id="1"
           Cabinet="Ferrate.cab"
           EmbedCab="yes"/>
    <StandardDirectory Id="ProgramFiles64Folder">
      <Directory Id="INSTALLDIR" Name="Ferrate">
            <Component Id="Servo"
                       Guid="b8f0c3a2-6d47-4e1f-9c35-0a7e2d9f4b16"
                       Bitness="always64">
              <File Id="ServoEXE"
                    Name="servoshell.exe"
                    DiskId="1"
                    Source="${windowize(exe_path)}\servoshell.exe"
                    KeyPath="yes">
              </File>
	            ${include_dependencies()}
            </Component>

            ${include_directory(resources_path, "resources")}
        </Directory>
      </StandardDirectory>

      <StandardDirectory Id="ProgramMenuFolder">
        <Directory Id="ProgramMenuDir" Name="Ferrate">
          <Component Id="ProgramMenuDir" Guid="3e9a7c55-1b2d-4f80-8e6a-c4d1f0a92b37">
            <RemoveFolder Id="ProgramMenuDir" On="both"/>
            <RegistryValue Root="HKCU"
                           Key="Software\Ferrate\Ferrate"
                           Type="string"
                           Value=""
                           KeyPath="yes"/>
            <Shortcut Id="StartMenuFerrate"
              Directory="ProgramMenuDir"
              Name="Ferrate"
              Target="[INSTALLDIR]servoshell.exe"
              WorkingDirectory="INSTALLDIR"
              Icon="servoshell.exe"/>
          </Component>
        </Directory>
      </StandardDirectory>

      <Feature Id="Complete" Level="1">
        <ComponentRef Id="Servo"/>
         % for c in components:
         <ComponentRef Id="${c}"/>
         % endfor
        <ComponentRef Id="ProgramMenuDir"/>
      </Feature>

      <Icon Id="servoshell.exe" SourceFile="${windowize(exe_path)}\servoshell.exe"/>
    </Package>
</Wix>
<%!
import os
import os.path as path
import re
import uuid
from servo.platform import host_triple

def make_id(s):
    s = s.replace("-", "_").replace("/", "_").replace("\\", "_")
    return "Id{}".format(s)

def listfiles(directory):
    return [f for f in os.listdir(directory)
            if path.isfile(path.join(directory, f))]

def listdirs(directory):
    return [f for f in os.listdir(directory)
            if path.isdir(path.join(directory, f))]

def listdeps(temp_dir):
    return [path.join(temp_dir, f) for f in os.listdir(temp_dir) if os.path.isfile(path.join(temp_dir, f)) and f != "servoshell.exe"]

def windowize(p):
    if not p.startswith("/"):
        return p
    return re.sub("^/([^/])+", "\\1:", p)

components = []
%>

<%def name="include_dependencies()">
% for f in listdeps(dir_to_temp):
              <File Id="${make_id(path.basename(f)).replace(".","").replace("+","x")}"
                    Name="${path.basename(f)}"
                    Source="${f}"
                    DiskId="1"/>
% endfor
</%def>

<%def name="include_directory(d, n)">
<Directory Id="${make_id(path.basename(d))}" Name="${n}">
  <Component Id="${make_id(path.basename(d))}"
             Guid="${uuid.uuid4()}"
             Bitness="always64">
    <CreateFolder/>
    <% components.append(make_id(path.basename(d))) %>
    % for f in listfiles(d):
    <File Id="${make_id(path.join(d, f).replace(dir_to_temp, ""))}"
          Name="${f}"
          Source="${windowize(path.join(d, f))}"
          DiskId="1"/>
    % endfor
  </Component>

  % for f in listdirs(d):
  ${include_directory(path.join(d, f), f)}
  % endfor
</Directory>
</%def>
